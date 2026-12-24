//! `tapectl cartridge erase` — overwrite a tape, with careful verification
//! (ADR-0012, 2026-10-12 items 51 and 52).
//!
//! Six steps, in this order, and nothing is written before the fourth:
//!
//! 1. **Identify, read-only.** The drive is opened read-only and the one
//!    medium-contact check every write path runs ([`session::contact_report`])
//!    reads File 0 and probes the seal marker at the position File 0 itself
//!    names. What it found is reported: the chip serial; File 0's label, uuid,
//!    layout version, writer and dates (#305); the seal and the front-index
//!    totals its embedded copy carries; or that File 0 is empty, unreadable,
//!    or not a tapectl ID thunk at all. A blank tape is reported blank and the
//!    command succeeds having done nothing — and so does an EMPTY File 0
//!    under the default short erase, which is exactly the state that erase
//!    leaves — once the catalog half of step 2 agrees (issue #536): a volume
//!    the catalog still has on that cartridge (by the chip serial) is
//!    refused if it is live, naming `cartridge mark-erased`, and if it is
//!    given up is owed its record, so the erase runs as for any recorded
//!    tape and is recorded.
//! 2. **Cross-check the catalog** by File 0's uuid and by the chip serial
//!    (the cartridge it names, and the volumes mounted on it). A volume the
//!    catalog has not given up ([`coverage::given_up`]: anything but
//!    `retired`/`erased`) is refused, naming `volume retire` — the only way to
//!    give one up. A tape and catalog that disagree about which cartridge a
//!    volume is on are refused too. Every fact is gathered before any of
//!    these refusals, so the facts are complete when they are shown.
//!    `--dry-run` stops here.
//! 3. **Consent** is the volume's label just read from the tape, typed:
//!    File 0's, or (DI-8) when File 0 is damaged, the one its seal names
//!    (for a tape tapectl did not write, the chip serial): at a terminal, or as
//!    `--confirm-label`, which must equal it. `--yes` never gives it
//!    ([`crate::cli::consent::confirm_typed`]). The prompt names whose
//!    volume the tape holds ([`EraseReport::consent_action`]). Before it,
//!    with the facts, a given-up volume's versions that no other copy
//!    counts for now are named, and a tapectl tape whose volume the
//!    catalog does not hold is said to be so, naming `catalog rebuild
//!    --from-volume` (ADR-0012 item 316).
//!
//! The facts ([`EraseReport::lines`]) are shown once, through the caller's
//! `show` ([`cartridge_erase_showing`]), before any refusal from step 2 on
//! and before consent is asked, whether or not stdin is a terminal (ADR-0012
//! item 216). A dry run and a tape with nothing to erase return them in the
//! report instead, for the caller to print with its verdict.
//!    No erase runs without a chip serial read in step 1: nothing else
//!    proves afterwards which cartridge was erased, or records it. Nor
//!    without its contact row, with the one volume File 0's uuid resolved
//!    named on it, and the chip's re-read in step 4 journalled: they are
//!    how `volume unretire` and `cartridge unretire` know of an erase that
//!    was never recorded (ADR-0012 item 341, RX-5).
//! 4. **Erase.** The drive is reopened read-write; File 0 is read again and
//!    must be what step 1 read, and the chip read again must report step 1's
//!    serial (the same tape is still loaded — File 0 alone cannot tell two
//!    unreadable tapes apart); then the default short erase writes one
//!    filemark at the beginning of the tape, or `--long` runs the st
//!    driver's long erase of the whole medium.
//! 5. **Verify.** Reopened read-only: File 0 must read back EMPTY (short) or
//!    BLANK (long), and the chip serial, read again, must be unchanged. Any
//!    failure from here on is never exit 2: the tape has been written.
//! 6. **Record**, only after a passing verify: the cartridge — registered by
//!    its chip serial as `available` if the catalog did not know it, or, if
//!    it did, its retired volumes marked `erased` and the cartridge returned
//!    to `available` the way `cartridge mark-erased` does (a
//!    `retired_permanent` cartridge keeps that status) — and one `erased`
//!    event. The whole command is one `cartridge_contacts` row (`cartridge
//!    erase`), with all three chip reads journalled against it and one
//!    post-command health sweep.
//!
//! The exit table is [`crate::error::EXIT_ERASE_INCONCLUSIVE`]'s.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::config::Config;
use crate::error::{Result, TapectlError};
use crate::policy::coverage;
use crate::store::{EraseMode, SmallRead, Store, TapeStore};
use crate::tape::contact::{ContactSlot, Operation};
use crate::tape::contact_runner::{AtRead, Timings};
use crate::tape::mam_journal::Hook;
use crate::tape::media_detect::{self, Detected};
use crate::volume::binding;
use crate::volume::format;
use crate::volume::session::{self, ContactOutcome};

/// What the command line asked for.
#[derive(Debug, Clone, Copy)]
pub struct EraseOptions<'a> {
    pub mode: EraseMode,
    /// `--confirm-label`: the consent for an unattended run.
    pub confirm_label: Option<&'a str>,
    /// `--dry-run`: identify and cross-check, then stop.
    pub dry_run: bool,
    pub block_size: usize,
}

/// What File 0 of the loaded tape is.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediumKind {
    /// Nothing recorded: end of data at the beginning of the tape.
    Blank,
    /// File 0 is a filemark and nothing else — what the short erase leaves.
    Empty,
    /// File 0 is a tapectl ID thunk.
    Tapectl,
    /// File 0 was read and is not a tapectl ID thunk.
    Foreign,
    /// File 0 could not be read, and the tape is not provably blank.
    Unreadable,
}

impl MediumKind {
    fn describe(self) -> &'static str {
        match self {
            MediumKind::Blank => "blank (end of data at the beginning of the tape)",
            MediumKind::Empty => "File 0 is EMPTY (a filemark at the beginning of the tape)",
            MediumKind::Tapectl => "a volume tapectl wrote",
            MediumKind::Foreign => "not written by tapectl",
            MediumKind::Unreadable => "File 0 unreadable",
        }
    }
}

/// What File 0 says, when it is a tapectl ID thunk. Every field is an
/// absence when missing — a damaged or older File 0 may lack any of them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct File0Report {
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub layout_version: Option<i64>,
    pub tapectl_version: Option<String>,
    pub created_at: Option<String>,
    pub load_count_at_write: Option<i64>,
    pub cartridge_serial: Option<String>,
    pub cartridge_identity_source: Option<String>,
}

/// The seal marker the tape's own File 0 points at, when it parsed.
#[derive(Debug, Clone, Serialize)]
pub struct SealReport {
    pub position: u32,
    pub volume: String,
    pub sealed_at: String,
    pub file_count: i32,
    /// Files and bytes the seal's embedded front-index copy lists.
    pub front_index_files: usize,
    pub front_index_bytes: u64,
}

/// A catalog volume the tape in the drive is, or is mounted on.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogVolume {
    #[serde(skip)]
    pub id: i64,
    pub label: String,
    pub uuid: Option<String>,
    pub status: String,
    pub condition: String,
    /// `"uuid"` (File 0's) or `"chip serial"` (an open mount on the
    /// cartridge the serial names).
    pub matched_by: &'static str,
}

/// The catalog's cartridge row for the chip serial.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogCartridge {
    pub barcode: String,
    pub status: String,
}

/// What the catalog was changed to say (step 6).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Recorded {
    pub cartridge: Option<String>,
    pub registered: bool,
    pub cartridge_status: Option<String>,
    pub volumes_erased: Vec<String>,
}

/// How the command ended, when it ended well.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EraseOutcome {
    /// Blank, or EMPTY under the short erase: nothing was written.
    NothingToErase,
    /// `--dry-run`: identified and cross-checked; nothing was written.
    WouldErase,
    /// Erased, verified and recorded.
    Erased,
}

/// Everything the command found and did — printed as text or `--json`.
#[derive(Debug, Clone, Serialize)]
pub struct EraseReport {
    pub device: String,
    pub mode: &'static str,
    pub chip_serial: Option<String>,
    pub medium: MediumKind,
    pub file0: Option<File0Report>,
    pub sealed: Option<SealReport>,
    /// Why a non-tapectl or unreadable File 0 is what it is.
    pub detail: Option<String>,
    pub catalog_volumes: Vec<CatalogVolume>,
    pub catalog_cartridge: Option<CatalogCartridge>,
    pub notes: Vec<String>,
    /// The word consent is given with: File 0's label, else the chip serial.
    pub confirm_label: Option<String>,
    pub outcome: EraseOutcome,
    /// What File 0 read as after the erase.
    pub medium_after: Option<MediumKind>,
    pub chip_serial_after: Option<String>,
    pub recorded: Option<Recorded>,
    /// A step after a verified erase that did not finish (ADR-0012
    /// 2026-10-07 item 33: the erase stands, the command exits 0).
    pub warnings: Vec<String>,
}

impl EraseReport {
    /// The report as an operator reads it, one line each — what is shown
    /// before consent is asked, and what the command prints.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.push(format!("tape in {}:", self.device));
        out.push(format!(
            "  chip serial:  {}",
            self.chip_serial.as_deref().unwrap_or("(none reported)")
        ));
        out.push(format!("  medium:       {}", self.medium.describe()));
        if let Some(f) = &self.file0 {
            let opt = |v: &Option<String>| v.clone().unwrap_or_else(|| "(absent)".into());
            out.push(format!("  File 0 label: {}", opt(&f.label)));
            out.push(format!("  File 0 uuid:  {}", opt(&f.uuid)));
            out.push(format!(
                "  layout:       {}, written by tapectl {}",
                f.layout_version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "(absent)".into()),
                opt(&f.tapectl_version)
            ));
            out.push(format!("  created:      {}", opt(&f.created_at)));
            if let Some(n) = f.load_count_at_write {
                out.push(format!("  chip loads when written: {n}"));
            }
            if let Some(s) = &f.cartridge_serial {
                out.push(format!(
                    "  File 0 names cartridge {s} ({})",
                    f.cartridge_identity_source
                        .as_deref()
                        .unwrap_or("identity source unknown")
                ));
            }
        }
        match &self.sealed {
            Some(s) => {
                out.push(format!(
                    "  SEALED:       volume {} at file {}, sealed {}",
                    s.volume, s.position, s.sealed_at
                ));
                out.push(format!(
                    "  front index:  {} files, {} bytes ({} files on tape)",
                    s.front_index_files, s.front_index_bytes, s.file_count
                ));
            }
            // Another layout's seal is not read (§7.6): nothing is said of it.
            None if self.medium == MediumKind::Tapectl && !self.other_layout() => {
                out.push("  sealed:       no seal marker found where File 0 points".into());
            }
            None => {}
        }
        if let Some(d) = &self.detail {
            out.push(format!("  {d}"));
        }
        if self.catalog_volumes.is_empty() && self.catalog_cartridge.is_none() {
            out.push("  catalog:      knows neither this volume nor this cartridge".into());
        }
        if let Some(c) = &self.catalog_cartridge {
            out.push(format!(
                "  catalog:      cartridge {} ({})",
                c.barcode, c.status
            ));
        }
        for v in &self.catalog_volumes {
            out.push(format!(
                "  catalog:      volume {} — {}, condition {} (matched by {})",
                v.label, v.status, v.condition, v.matched_by
            ));
        }
        if self.catalog_lacks_the_volume() && self.sealed.is_some() {
            out.push(format!(
                "  catalog:      the catalog does not hold this volume. If it is this \
                 catalog's own (written after the backup a `db import` put back, or recorded \
                 in a catalog that was lost), `tapectl catalog rebuild --from-volume --device \
                 {} --key <KEY>` puts it back from the tape: erase it only if it is not",
                self.device
            ));
        }
        for n in &self.notes {
            out.push(format!("  note: {n}"));
        }
        out
    }

    /// Whether File 0 states a layout other than this tapectl's: a tapectl
    /// volume whose seal was not read (`volume-format-v3.md` §7.6).
    fn other_layout(&self) -> bool {
        matches!(
            self.file0.as_ref().and_then(|f| f.layout_version),
            Some(v) if v != format::LAYOUT_VERSION
        )
    }

    /// Whether the tape holds a volume tapectl wrote that this catalog does not hold
    /// (ADR-0012 item 316): it is named (File 0's label, or its seal's), and
    /// no volume of the catalog was found by File 0's uuid or by its seal's
    /// label, where there is a uuid or a seal to find it by. Not "another
    /// catalog's volume": after a `db import` of an older backup it is this
    /// catalog's own newest tape, which `catalog rebuild --from-volume` puts
    /// back.
    fn catalog_lacks_the_volume(&self) -> bool {
        let identified =
            self.file0.as_ref().and_then(|f| f.uuid.as_ref()).is_some() || self.sealed.is_some();
        self.medium == MediumKind::Tapectl
            && self.label().is_some()
            && identified
            && !self.notes.iter().any(|n| n.contains(WEARS_THE_SEALS_LABEL))
            && !self
                .catalog_volumes
                .iter()
                .any(|v| v.matched_by == "uuid" || v.matched_by == "seal label")
    }

    /// What consent is asked for, naming whose volume the tape holds as the
    /// facts say (ADR-0012 items 216 and 316): `short ERASE the tape in
    /// <device> (UPG-1, the catalog does not hold this volume)`.
    pub fn consent_action(&self) -> String {
        format!(
            "{} ERASE the tape in {} ({})",
            self.mode,
            self.device,
            self.whose()
        )
    }

    /// The volume's label: File 0's, or (DI-8, #613) on a tapectl volume
    /// whose File 0 is damaged, the one its seal names. The consent word.
    fn label(&self) -> Option<&str> {
        let sealed = match (self.medium, &self.sealed) {
            (MediumKind::Tapectl, Some(s)) => Some(s.volume.as_str()),
            _ => None,
        };
        self.file0
            .as_ref()
            .and_then(|f| f.label.as_deref())
            .or(sealed)
    }

    /// Whose volume the tape holds: this catalog's (found by File 0's uuid,
    /// with its status), one the catalog does not hold (a uuid or a seal it
    /// does not know), or what the medium is when it holds no volume at all.
    fn whose(&self) -> String {
        let label = self.label();
        match (self.medium, label) {
            (MediumKind::Tapectl, Some(label)) => {
                match self.catalog_volumes.iter().find(|v| v.matched_by == "uuid") {
                    Some(v) if v.label == label => {
                        format!("{label}, this catalog's {} volume", v.status)
                    }
                    Some(v) => format!(
                        "{label}, this catalog's {} volume \"{}\"",
                        v.status, v.label
                    ),
                    None if self.catalog_lacks_the_volume() => {
                        format!("{label}, the catalog does not hold this volume")
                    }
                    None => format!("{label}, {}", self.medium.describe()),
                }
            }
            (kind @ (MediumKind::Blank | MediumKind::Empty), _) => {
                match self.catalog_volumes.first() {
                    // #536: the record a given-up volume is owed.
                    Some(v) => format!(
                        "{}; the catalog's {} volume {} is on this cartridge",
                        kind.describe(),
                        v.status,
                        v.label
                    ),
                    None => kind.describe().to_string(),
                }
            }
            (kind, _) => kind.describe().to_string(),
        }
    }
}

/// `tapectl cartridge erase` on `device`, the production seams: the drive's
/// own chip, the real contact. The facts are shown nowhere: the caller
/// prints the report. [`cartridge_erase_showing`] is the command's.
pub fn cartridge_erase(
    conn: &Connection,
    config: &Config,
    device: &str,
    opts: EraseOptions<'_>,
) -> Result<EraseReport> {
    cartridge_erase_showing(conn, config, device, opts, &mut |_| {})
}

/// [`cartridge_erase`], with `show` given the facts ([`EraseReport::lines`])
/// once, at the point they must be seen: before a refusal from the catalog
/// cross-check on, and before consent is asked (ADR-0012 item 216). A dry
/// run, or a tape with nothing to erase, does not call it: the report it
/// returns carries the facts.
pub fn cartridge_erase_showing(
    conn: &Connection,
    config: &Config,
    device: &str,
    opts: EraseOptions<'_>,
    show: &mut dyn FnMut(&[String]),
) -> Result<EraseReport> {
    let backend = crate::config::resolve_lto_backend(config, Some(device))?;
    let sg = backend.device_sg.clone();
    let mut chip = || media_detect::detect(device, &sg);
    // The contact runner opens the contact at the chip read and closes it
    // (issue #650 D1); a refusal above that read leaves the slot empty.
    let mut contact = ContactSlot::empty();
    erase_with_showing(conn, config, device, opts, &mut contact, &mut chip, show)
}

/// [`cartridge_erase`] with the chip and the contact's test seams injected.
/// The store is opened through `TapeStore::open`/`open_read`, which a test
/// replaces with an in-memory tape (`store::injected`). The facts are shown
/// nowhere; the write path's tests drive the erase through it.
#[cfg(test)]
pub(crate) fn erase_with<'c>(
    conn: &'c Connection,
    config: &Config,
    device: &str,
    opts: EraseOptions<'_>,
    contact: &mut ContactSlot<'c>,
    chip: &mut dyn FnMut() -> Detected,
) -> Result<EraseReport> {
    erase_with_showing(conn, config, device, opts, contact, chip, &mut |_| {})
}

/// [`erase_with`], the facts given to `show` ([`cartridge_erase_showing`]).
pub(crate) fn erase_with_showing<'c>(
    conn: &'c Connection,
    config: &Config,
    device: &str,
    opts: EraseOptions<'_>,
    contact: &mut ContactSlot<'c>,
    chip: &mut dyn FnMut() -> Detected,
    show: &mut dyn FnMut(&[String]),
) -> Result<EraseReport> {
    // STRICT, as every write path (ADR-0010): an erase writes.
    let backend = crate::config::resolve_lto_backend(config, Some(device))?;
    let drive_gen = backend.native_generation()?;
    crate::tape::media_detect::ensure_medium_loaded(device)?;
    let before = chip();

    // THE CONTACT BEGINS HERE, at the first chip read, as `volume init`'s:
    // the contact runner opens it on that read and journals it. One
    // post-command sweep, on every outcome the contact saw (ADR-0013's
    // 2026-09-23 evening amendment). Best-effort.
    contact.run(
        conn,
        AtRead {
            config,
            operation: Operation::CartridgeErase,
            device,
            backend,
            volume_id: None,
            timings: Timings::DrainOwn,
        },
        move || before,
        |guard, before| erase_in_contact(conn, device, opts, drive_gen, before, chip, guard, show),
        |_, _| {},
    )
}

/// What step 1 read, beside the report.
struct Identified {
    report: EraseReport,
    /// File 0 as read: its bytes, `Oversized`, or unreadable (`None`) — what
    /// step 4 compares the read-write open's own read against.
    file0: File0Read,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum File0Read {
    Bytes(Vec<u8>),
    Oversized,
    Unreadable,
}

fn read_file0(store: &mut dyn Store) -> File0Read {
    match crate::volume::tape_map::read_file0_small(store) {
        Ok(SmallRead::Bytes(b)) => File0Read::Bytes(b),
        Ok(SmallRead::Oversized) => File0Read::Oversized,
        Err(_) => File0Read::Unreadable,
    }
}

/// A key no ID thunk carries, so [`session::contact_report`]'s identity
/// comparison never matches and every File 0 is reported as what it is.
const NO_EXPECTED_IDENTITY: &str = "\u{0}";

/// Step 1, over an open store.
fn identify(
    store: &mut dyn Store,
    device: &str,
    mode: EraseMode,
    serial: Option<&str>,
) -> Identified {
    let (outcome, facts) =
        session::contact_report(store, NO_EXPECTED_IDENTITY, NO_EXPECTED_IDENTITY, None);
    let file0_read = match (&outcome, facts.file0()) {
        (_, Some(b)) => File0Read::Bytes(b.to_vec()),
        (ContactOutcome::IdentityMismatch { found: None }, None) => File0Read::Oversized,
        _ => File0Read::Unreadable,
    };
    // DI-8 (#613): a File 0 that read, is not empty and is no ID thunk may be
    // a damaged one; its seal, found by File 3's plan, is asked. Every other
    // outcome reads nothing more here.
    let seal_by_plan = match (&outcome, &file0_read) {
        (ContactOutcome::IdentityMismatch { found: None }, File0Read::Bytes(b))
            if !b.is_empty() =>
        {
            crate::volume::tape_map::seal_by_front_index_plan(store)
        }
        _ => None,
    };
    let mut report = EraseReport {
        device: device.to_string(),
        mode: mode.as_str(),
        chip_serial: serial.map(str::to_string),
        medium: MediumKind::Unreadable,
        file0: None,
        sealed: None,
        detail: None,
        catalog_volumes: Vec::new(),
        catalog_cartridge: None,
        notes: Vec::new(),
        confirm_label: None,
        outcome: EraseOutcome::NothingToErase,
        medium_after: None,
        chip_serial_after: None,
        recorded: None,
        warnings: Vec::new(),
    };
    match &outcome {
        ContactOutcome::Blank => report.medium = MediumKind::Blank,
        ContactOutcome::EmptyFileZero => report.medium = MediumKind::Empty,
        ContactOutcome::FileZeroUnreadable { error } => {
            report.medium = MediumKind::Unreadable;
            report.detail = Some(format!(
                "File 0 could not be read in tapectl's fixed blocks ({error}) and the tape is \
                 not provably blank: it was written in another block size (not by tapectl), \
                 or the medium or the drive has an error. The first block's size is not \
                 measured."
            ));
        }
        // DI-8 (#613; `volume-format-v3.md` §1.2 rules 2 and 6): a File 0
        // that reads and does not parse, on a tape whose seal reads where its
        // front index plans it, is a damaged File 0 of a tapectl volume, not
        // a foreign tape. The label the seal names is the consent word, as
        // File 0's is for a tape whose File 0 reads (#587's treatment of
        // another layout).
        ContactOutcome::IdentityMismatch { found: None } if seal_by_plan.is_some() => {
            report.medium = MediumKind::Tapectl;
            if let Some((position, seal)) = &seal_by_plan {
                report.detail = Some(format!(
                    "File 0 does not parse as a tapectl ID thunk: a damaged File 0 \
                     (volume-format-v3.md §1.2 rule 2). The seal marker at tape position \
                     {position}, found by the front index's (File 3's) plan (§1.2 rule 6), names volume \
                     \"{}\": this is a tapectl volume",
                    seal.volume
                ));
            }
        }
        ContactOutcome::IdentityMismatch { found: None } => {
            report.medium = MediumKind::Foreign;
            report.detail = Some(match &file0_read {
                File0Read::Bytes(b) => format!(
                    "File 0 holds {} bytes in tapectl's fixed blocks and is not a tapectl ID \
                     thunk: this tape was not written by tapectl",
                    b.len()
                ),
                _ => format!(
                    "File 0 is larger than {} bytes, so it is no tapectl ID thunk: this tape \
                     was not written by tapectl",
                    crate::store::SMALL_FILE_CAP
                ),
            });
        }
        ContactOutcome::IdentityMismatch { found: Some(_) }
        | ContactOutcome::Matches
        | ContactOutcome::AlreadySealed { .. } => {
            report.medium = MediumKind::Tapectl;
        }
        // `volume-format-v3.md` §7.6 (item 269; #560): a volume of
        // another layout. File 0's label and layout are all that was read;
        // the label is the consent word, as for any tapectl tape, and the
        // catalog cross-check below gates the erase as it does for one.
        ContactOutcome::OtherLayout(other) => {
            report.medium = MediumKind::Tapectl;
            report.detail = Some(other.sentence());
        }
        // Issue #460. File 0 parsed, so this is a tapectl tape, and the
        // typed label File 0 carries is still the consent word. What cannot
        // be told is whether it is SEALED: said, not guessed. The catalog
        // cross-check below (a volume this catalog still counts is refused,
        // naming `volume retire`) is what gates the erase, exactly as it
        // does for a tape whose seal reads.
        ContactOutcome::SealUnreadable { position, error } => {
            report.medium = MediumKind::Tapectl;
            report.detail = Some(format!(
                "the seal marker could not be read at tape position {position} ({error}), and \
                 the tape is not shown to end before it: whether this volume is SEALED is not \
                 known. Erasing it destroys it either way"
            ));
        }
    }
    if let File0Read::Bytes(bytes) = &file0_read {
        if report.medium == MediumKind::Tapectl {
            let text = String::from_utf8_lossy(bytes);
            let ids = binding::file0_facts_from_text(&text);
            let claims = format::parse_id_thunk_claims(&text).ok();
            let prov = format::parse_id_thunk_provenance(&text).unwrap_or_default();
            report.file0 = Some(File0Report {
                label: ids.label,
                uuid: ids.uuid,
                layout_version: claims.as_ref().and_then(|c| c.layout_version),
                tapectl_version: claims.and_then(|c| c.tapectl_version),
                created_at: prov.created_at,
                load_count_at_write: prov.load_count_at_write,
                cartridge_serial: ids.media.as_ref().map(|m| m.cartridge_serial.clone()),
                cartridge_identity_source: ids.media.and_then(|m| m.cartridge_identity_source),
            });
        }
    }
    // File 0 of another layout is known by its label and layout alone, even
    // when its body is not this layout's TOML (§7.6; #587): the label is the
    // consent word, and the layout is what `other_layout` asks.
    if let (ContactOutcome::OtherLayout(other), Some(f0)) = (&outcome, report.file0.as_mut()) {
        if f0.label.is_none() {
            f0.label = other.label.clone();
        }
        if f0.layout_version.is_none() {
            f0.layout_version = Some(other.layout);
        }
    }
    // The seal File 0 points to, or (DI-8) the one File 3's plan found.
    let sealed = match outcome {
        ContactOutcome::AlreadySealed { seal_position } => facts
            .seal_bytes(seal_position)
            .and_then(|b| format::parse_seal_marker(&String::from_utf8_lossy(&b)).ok())
            .map(|seal| (seal_position, seal)),
        _ => seal_by_plan,
    };
    if let Some((seal_position, seal)) = sealed {
        report.sealed = Some(SealReport {
            position: seal_position,
            volume: seal.volume,
            sealed_at: seal.sealed_at,
            file_count: seal.file_count,
            front_index_files: seal.files.len(),
            front_index_bytes: seal.files.iter().filter_map(|f| f.size_bytes).sum(),
        });
    }
    report.confirm_label = match (report.label(), serial) {
        (Some(l), _) => Some(l.to_string()),
        (_, Some(s)) => Some(s.to_string()),
        _ => None,
    };
    Identified {
        report,
        file0: file0_read,
    }
}

/// The words of the note that says a given-up volume of this catalog wears
/// the label a damaged File 0's seal names: the catalog may then hold the
/// tape's volume, and is not said not to ([`EraseReport::catalog_lacks_the_volume`]).
const WEARS_THE_SEALS_LABEL: &str = "wears the label the seal names";

/// What step 2 found, with the session locks it holds.
struct CrossChecked {
    cartridge: Option<binding::CartridgeRow>,
    volumes: Vec<CatalogVolume>,
    _locks: Vec<crate::staging::lock::VolumeLock>,
}

/// Step 2: the catalog, by File 0's uuid and by the chip serial. Read-only;
/// every refusal here leaves the tape untouched. Every fact is in `report`
/// before the first refusal, so the facts shown with a refusal are whole.
fn cross_check(
    conn: &Connection,
    device: &str,
    report: &mut EraseReport,
    serial: Option<&str>,
) -> Result<CrossChecked> {
    // The cartridge the chip names — by its confirmed serial, else by one
    // operator claim — through the one lookup `volume init` uses; it refuses
    // an ambiguous claim itself.
    let mut cartridge = binding::lookup_cartridge(conn, serial, None)?.row;
    // Whether the chip's serial found a row; a row taken further down by the
    // volume File 0 names (TC-1) is not one the serial found.
    let found_by_chip = cartridge.is_some();

    let mut volumes: Vec<CatalogVolume> = Vec::new();
    let mut contradiction: Option<TapectlError> = None;
    // The barcode of the row the catalog has File 0's volume on, whatever
    // that row says of its serial: this cartridge is that row or none.
    let mut named_row: Option<String> = None;
    let file0_uuid = report.file0.as_ref().and_then(|f| f.uuid.clone());
    if let Some(uuid) = &file0_uuid {
        let row = conn
            .query_row(
                "SELECT id, label, uuid, status, observed_condition FROM volumes WHERE uuid = ?1",
                params![uuid],
                |r| {
                    Ok(CatalogVolume {
                        id: r.get(0)?,
                        label: r.get(1)?,
                        uuid: r.get(2)?,
                        status: r.get(3)?,
                        condition: r.get(4)?,
                        matched_by: "uuid",
                    })
                },
            )
            .optional()?;
        if let Some(v) = row {
            // Which cartridge the catalog has this volume on. A recorded
            // serial that is not the chip's is two KNOWN identities
            // disagreeing: refused, as every contact refuses it (#193).
            let mounted_on: Option<(i64, String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT c.id, c.barcode, c.serial_number, c.operator_serial
                     FROM cartridge_volumes cv
                     JOIN cartridges c ON c.id = cv.cartridge_id
                     WHERE cv.volume_id = ?1 AND cv.unmounted_at IS NULL",
                    params![v.id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            named_row = mounted_on.as_ref().map(|(_, barcode, ..)| barcode.clone());
            // Review 16 TC-1: the chip's serial found no row, and the volume
            // File 0 names is mounted on a row with no chip serial recorded.
            // That row is this cartridge, by the proof item 365 Q8 takes for
            // teaching a bound row its serial: step 6 teaches it the serial
            // and frees it, and registers no second row. A claim on the row
            // that is not the chip's serial would refuse that record after
            // the erase (`record_medium_serial`), so it is refused here.
            if let (None, Some(loaded), Some((id, barcode, None, claim))) =
                (&cartridge, serial, &mounted_on)
            {
                match claim {
                    Some(claimed) if claimed != loaded => {
                        contradiction = Some(TapectlError::Other(format!(
                            "cartridge erase refused: File 0 names volume \"{}\" (uuid {uuid}), \
                             which the catalog has on cartridge {barcode}, and that cartridge \
                             asserts operator-claimed serial {claimed}, but the chip in {device} \
                             reports serial {loaded}. Either the assertion is wrong or the \
                             cartridge in {device} is not {barcode}, and tapectl will not erase \
                             on a contradiction. If the assertion is wrong: `tapectl cartridge \
                             edit {barcode} --serial {loaded}`, then erase. If it is right, \
                             this is another cartridge, which the catalog has no record of: \
                             load {barcode} itself (`tapectl cartridge info {barcode}` shows \
                             where it is) and erase that one. Nothing was written.",
                            v.label
                        )));
                    }
                    _ => cartridge = binding::cartridge_row_by_id(conn, *id)?,
                }
            }
            if let (Some((_, barcode, Some(recorded), _)), Some(loaded)) = (&mounted_on, serial) {
                if recorded != loaded {
                    contradiction = Some(TapectlError::Other(format!(
                        "cartridge erase refused: File 0 names volume \"{}\" (uuid {uuid}), \
                         which the catalog has on cartridge {barcode} (serial {recorded}), \
                         but the chip in {device} reports serial {loaded}. The tape and the \
                         catalog disagree about which cartridge this is, and tapectl will \
                         not erase on a contradiction. `tapectl volume identify --device \
                         {device}` shows the tape; `tapectl cartridge info {barcode}` the \
                         catalog's side. Nothing was written.",
                        v.label
                    )));
                }
            }
            volumes.push(v);
        }
    }
    // The cartridge will be registered under its serial in step 6; a row
    // already wearing that serial as its BARCODE would collide there, after
    // the tape is erased. Refused below, with the remedies
    // `register_from_chip` names. A serial-less row taken as the cartridge
    // above is not registered, but would be taught the serial another row
    // wears as its barcode (one name for two rows): refused the same, unless
    // it is that row itself.
    let barcode_collision = match serial {
        Some(s) if !found_by_chip => match binding::select_cartridge(conn, "barcode", s)? {
            Some(wearer) if cartridge.as_ref().is_none_or(|c| c.id != wearer.id) => {
                Some(TapectlError::Other(match (&cartridge, &named_row) {
                    // The row was taken above, by the volume File 0 names:
                    // it IS this cartridge, so the row wearing the serial as
                    // its barcode is another, and only its barcode is in the
                    // way. Never `cartridge edit {s} --serial {s}` here: the
                    // chip would then find that other row, and the erase
                    // would free it and leave this one bound.
                    (Some(taken), _) => format!(
                        "cartridge erase refused: the chip reports serial {s}, and File 0 \
                         names a volume the catalog has on cartridge {}, which has no serial \
                         recorded: the erase would give it this one. But another cartridge is \
                         registered under the BARCODE \"{s}\", and a serial may not be another \
                         cartridge's name. Give that one another barcode: `tapectl cartridge \
                         relabel {s} <new-barcode>`, then erase. Nothing was written.",
                        taken.barcode
                    ),
                    // File 0's volume names a row that was not taken (its
                    // serial or its claim is not the chip's): still never
                    // the edit, for the same reason. The barcode is moved
                    // out of the way, and the erase then says what the row
                    // and the chip disagree on.
                    (None, Some(named)) if named != s => format!(
                        "cartridge erase refused: the chip reports serial {s}, and File 0 \
                         names a volume the catalog has on cartridge {named}. Another \
                         cartridge is registered under the BARCODE \"{s}\", and a serial may \
                         not be another cartridge's name. Give that one another barcode: \
                         `tapectl cartridge relabel {s} <new-barcode>`, then erase. Nothing \
                         was written."
                    ),
                    _ => format!(
                        "cartridge erase refused: the chip reports serial {s}, which no \
                         cartridge carries as its serial, but a cartridge is registered under \
                         the BARCODE \"{s}\". tapectl cannot tell whether it is this cartridge. \
                         If it is: `tapectl cartridge edit {s} --serial {s}`, then erase. If it \
                         is not: `tapectl cartridge relabel {s} <new-barcode>`. Nothing was \
                         written."
                    ),
                }))
            }
            _ => None,
        },
        _ => None,
    };
    report.catalog_cartridge = cartridge.as_ref().map(|c| CatalogCartridge {
        barcode: c.barcode.clone(),
        status: c.status.clone(),
    });
    if let Some(c) = &cartridge {
        for v in mounted_on(conn, c.id)? {
            if !volumes.iter().any(|known| known.id == v.id) {
                volumes.push(v);
            }
        }
    }
    // DI-8 (#613): a tapectl volume whose File 0 is damaged gave no uuid; the
    // label its seal names finds the volume instead, so a volume the catalog
    // has not given up is refused here as it is by the uuid of a whole File 0.
    // A label is not an identity (a volume this catalog does not hold may
    // wear it), so a given-up volume found only by it is said, and not
    // recorded erased.
    if let (None, Some(seal)) = (&file0_uuid, &report.sealed) {
        let row = conn
            .query_row(
                "SELECT id, label, uuid, status, observed_condition FROM volumes WHERE label = ?1",
                params![seal.volume],
                |r| {
                    Ok(CatalogVolume {
                        id: r.get(0)?,
                        label: r.get(1)?,
                        uuid: r.get(2)?,
                        status: r.get(3)?,
                        condition: r.get(4)?,
                        matched_by: "seal label",
                    })
                },
            )
            .optional()?;
        if let Some(v) = row.filter(|v| !volumes.iter().any(|known| known.id == v.id)) {
            if coverage::is_given_up(conn, v.id)? {
                report.notes.push(format!(
                    "this catalog's {} volume \"{}\" {WEARS_THE_SEALS_LABEL}; File 0 gives no \
                     uuid to show it is the volume on this tape, so the erase does not record it \
                     erased",
                    v.status, v.label
                ));
            } else {
                volumes.push(v);
            }
        }
    }
    // A label that coincides with a different volume of this catalog is not
    // the same volume (the uuid is the identity); said, not refused.
    if let Some(f) = &report.file0 {
        if let Some(label) = &f.label {
            let other: Option<Option<String>> = conn
                .query_row(
                    "SELECT uuid FROM volumes WHERE label = ?1",
                    params![label],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(other_uuid) = other {
                if other_uuid != f.uuid {
                    report.notes.push(format!(
                        "this catalog has a volume also labelled \"{label}\", with a different \
                         uuid: it is not the volume on this tape, and erasing this tape does not \
                         touch it"
                    ));
                }
            }
        }
    }
    report.catalog_volumes = volumes.clone();

    // The refusals, in the order they have always had, now that every fact
    // is in the report.
    if let Some(refusal) = barcode_collision.or(contradiction) {
        return Err(refusal);
    }
    for v in &volumes {
        refuse_unless_given_up(conn, device, v)?;
    }
    // ADR-0012 item 365 (Q2, review 15 G1-1): a tape no cartridge row knows
    // by its serial, whose File 0 gives no uuid, may be a cartridge the
    // catalog holds by barcode alone. Erasing it while such a row holds a
    // volume not given up could destroy that volume unseen: refused, naming
    // how to give the row its serial.
    if let (None, None, Some(s)) = (&cartridge, &file0_uuid, serial) {
        refuse_while_a_serial_less_row_holds_a_live_volume(conn, s)?;
    }
    before_the_locks();
    // A live session on one of them refuses here (issue #376): nothing may
    // erase a tape under its writer, or under a verify.
    let mut locks = Vec::new();
    for v in &volumes {
        locks.push(crate::staging::lock::acquire_volume(conn, v.id, &v.label)?);
    }
    // ADR-0012 item 339 (DELTA-2): read again under the locks. A `volume
    // unretire` that committed between the reading above and the lock put the
    // volume back in service, and the unretires take this lock, so from here
    // none can. Refused as the first reading refuses, in its words, with the
    // status read now.
    for v in &volumes {
        let (status, condition): (String, String) = conn.query_row(
            "SELECT status, observed_condition FROM volumes WHERE id = ?1",
            params![v.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        refuse_unless_given_up(
            conn,
            device,
            &CatalogVolume {
                status,
                condition,
                ..v.clone()
            },
        )?;
    }
    Ok(CrossChecked {
        cartridge,
        volumes,
        _locks: locks,
    })
}

/// The cross-check's refusal (ADR-0012 item 365, Q2) when a cartridge row
/// with no serial at all, neither the chip's nor an operator's claim, holds
/// a volume the catalog has not given up: the unidentified tape in the drive
/// may be that cartridge.
fn refuse_while_a_serial_less_row_holds_a_live_volume(
    conn: &Connection,
    serial: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, barcode FROM cartridges
         WHERE serial_number IS NULL AND operator_serial IS NULL ORDER BY barcode",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut held = Vec::new();
    for (id, barcode) in rows {
        for v in mounted_on(conn, id)? {
            if !coverage::is_given_up(conn, v.id)? {
                held.push(format!(
                    "cartridge \"{barcode}\" (volume \"{}\", {}): `tapectl cartridge edit \
                     {barcode} --serial {serial}` if it is this one",
                    v.label, v.status
                ));
            }
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    Err(TapectlError::Other(format!(
        "cartridge erase refused: the chip reports serial {serial}, which no cartridge carries, \
         and File 0 gives no uuid to say which volume this tape is. A cartridge the catalog \
         knows by barcode alone, with no serial recorded, holds a volume it has not given up, \
         and this tape may be that cartridge: {}. Once each such cartridge has its serial \
         (`tapectl cartridge edit <barcode> --serial <chip>`, the chip's serial read when it is \
         loaded), the erase knows which cartridge it holds. Nothing was written.",
        held.join("; ")
    )))
}

/// The cross-check's refusal of a volume the catalog has not given up
/// (`coverage::is_given_up`): `volume retire` is the only way to give one up.
fn refuse_unless_given_up(conn: &Connection, device: &str, v: &CatalogVolume) -> Result<()> {
    if coverage::is_given_up(conn, v.id)? {
        return Ok(());
    }
    let copy = if coverage::counts_as_copy(conn, &v.label)? {
        "it counts as a live copy"
    } else {
        "the catalog has not given it up"
    };
    Err(TapectlError::Other(format!(
        "cartridge erase refused: the tape in {device} holds volume \"{}\" (matched by \
         {}), which the catalog holds as {} (condition {}) — {copy}. `volume retire` is \
         the only way to give a volume up (ADR-0012, 2026-10-12 item 51): run \
         `tapectl volume retire {}`, then erase. Nothing was written.",
        v.label, v.matched_by, v.status, v.condition, v.label
    )))
}

#[cfg(test)]
thread_local! {
    /// A test's step between the cross-check's first reading of each
    /// volume's given-up status and its locks ([`before_the_locks`]): what
    /// another command commits in that window (ADR-0012 item 339, DELTA-2).
    pub(crate) static BEFORE_THE_LOCKS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn before_the_locks() {
    if let Some(step) = BEFORE_THE_LOCKS.with(|hook| hook.borrow_mut().take()) {
        step();
    }
}

#[cfg(not(test))]
fn before_the_locks() {}

/// The open mounts on cartridge `cartridge_id`, as the cross-check reports
/// them: matched by the chip serial.
fn mounted_on(conn: &Connection, cartridge_id: i64) -> Result<Vec<CatalogVolume>> {
    let mut stmt = conn.prepare(
        "SELECT v.id, v.label, v.uuid, v.status, v.observed_condition
         FROM cartridge_volumes cv JOIN volumes v ON v.id = cv.volume_id
         WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL ORDER BY v.id",
    )?;
    let mounted = stmt
        .query_map(params![cartridge_id], |r| {
            Ok(CatalogVolume {
                id: r.get(0)?,
                label: r.get(1)?,
                uuid: r.get(2)?,
                status: r.get(3)?,
                condition: r.get(4)?,
                matched_by: "chip serial",
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(mounted)
}

/// Issue #536: what the catalog still has on the cartridge whose tape reads
/// blank or EMPTY, read-only, before "nothing to erase" is said. Found by the
/// chip serial alone (such a tape has no File 0 to name a uuid), so with no
/// serial, or a serial no cartridge carries, nothing is found and nothing
/// changes. Fills the report's catalog lines. A volume the catalog has not
/// given up refuses, naming `cartridge mark-erased` with the flag it needs
/// from the cartridge's status (the tape untouched, exit 2). Returns the
/// given-up volumes still to be recorded erased: empty when nothing is owed.
fn owed_on_a_tape_with_nothing_on_it(
    conn: &Connection,
    device: &str,
    report: &mut EraseReport,
    serial: Option<&str>,
) -> Result<Vec<String>> {
    let Some(serial) = serial else {
        return Ok(Vec::new());
    };
    // ADR-0012 item 365 (Q2, review 15 G1-2): by the serial or an
    // operator's claim of it, the one lookup the cross-check uses.
    let Some(cartridge) = binding::lookup_cartridge(conn, Some(serial), None)?.row else {
        return Ok(Vec::new());
    };
    report.catalog_cartridge = Some(CatalogCartridge {
        barcode: cartridge.barcode.clone(),
        status: cartridge.status.clone(),
    });
    let volumes = mounted_on(conn, cartridge.id)?;
    report.catalog_volumes = volumes.clone();
    let reads = match report.medium {
        MediumKind::Blank => "blank",
        _ => "EMPTY (a filemark at its beginning)",
    };
    for v in &volumes {
        if coverage::is_given_up(conn, v.id)? {
            continue;
        }
        let copy = if coverage::counts_as_copy(conn, &v.label)? {
            "it counts as a live copy"
        } else {
            "the catalog has not given it up"
        };
        let barcode = &cartridge.barcode;
        let remedy = match cartridge.status.as_str() {
            // `mark-erased` refuses a retired_permanent cartridge outright
            // (ADR-0011): the volume is given up by `volume retire`.
            "retired_permanent" => format!(
                "`tapectl volume retire {}` (the cartridge is retired_permanent, which \
                 `cartridge mark-erased` refuses)",
                v.label
            ),
            // The end of the retire -> erase -> mark-erased lifecycle: no
            // consent asked.
            "pending_erase" => format!("`tapectl cartridge mark-erased {barcode}`"),
            other => format!(
                "`tapectl cartridge mark-erased {barcode} --force` (from cartridge status \
                 {other} it asks consent: --force, or the global --yes)"
            ),
        };
        return Err(TapectlError::Other(format!(
            "cartridge erase refused: the tape in {device} reads {reads}, so there is nothing \
             on it to erase, but the catalog has volume \"{}\" on this cartridge ({barcode}, \
             matched by chip serial) as {} (condition {}) — {copy}. The tape and the catalog \
             disagree, and the catalog goes on counting what the tape does not hold until it \
             is told. If the volume's bytes are gone (the tape was erased by hand, or never \
             held them), say so: {remedy}; it refuses while the volume holds the last copy of \
             a unit, and names how to make another first (from staging, or from the source \
             on disk: a copy-out from this tape cannot read a blank one). If they are not gone (another tape wears \
             this cartridge's chip, or the drive cannot read it), `tapectl volume identify \
             --device {device}` shows the tape. Nothing was written.",
            v.label, v.status, v.condition
        )));
    }
    Ok(volumes
        .into_iter()
        .filter(|v| v.status != "erased")
        .map(|v| v.label)
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn erase_in_contact(
    conn: &Connection,
    device: &str,
    opts: EraseOptions<'_>,
    drive_gen: crate::media::Generation,
    before: &Detected,
    chip: &mut dyn FnMut() -> Detected,
    guard: &crate::tape::contact::ContactGuard<'_>,
    show: &mut dyn FnMut(&[String]),
) -> Result<EraseReport> {
    let serial = before.mam.serial.as_deref();

    // ── 1. identify, read-only ──
    let mut store = TapeStore::open_read(device, opts.block_size)?;
    let Identified { mut report, file0 } = identify(&mut store, device, opts.mode, serial);
    drop(store);
    // Issue #434: an unreadable File 0 on a cartridge whose chip reads zero
    // MiB ever written is not "another block size" or "a medium error" -- it
    // is a cartridge no drive has written, which has no end-of-data mark to
    // prove itself blank by. Said as that, and with what `volume init` will
    // do with it (the same chip reading, `binding::chip_blank_proof`).
    if report.medium == MediumKind::Unreadable {
        if let Some(binding::BlankProof::Chip { .. }) = binding::chip_blank_proof(&before.mam) {
            report.detail = Some(
                "never written (chip: 0 MiB written in its life): File 0 cannot be read and \
                 the tape has no end-of-data mark to prove itself blank by, because no drive \
                 ever wrote it. `volume init` takes the chip's word for it and needs no \
                 `--force`; there is nothing here to erase."
                    .to_string(),
            );
        }
    }

    let nothing_to_do = match report.medium {
        MediumKind::Blank => true,
        MediumKind::Empty => opts.mode == EraseMode::Short,
        _ => false,
    };
    if nothing_to_do {
        // Issue #536: the catalog half first, read-only. A tape with nothing
        // on it is "nothing to erase" only while the catalog agrees: a volume
        // it still has on this cartridge (by the chip serial; a blank or
        // EMPTY tape names no uuid) is refused if live, and if given up is
        // owed the record its erase never got, which the erase below makes.
        let owed = match owed_on_a_tape_with_nothing_on_it(conn, device, &mut report, serial) {
            Ok(owed) => owed,
            Err(e) => {
                show(&report.lines());
                return Err(e);
            }
        };
        if owed.is_empty() {
            report.notes.push(match report.medium {
                MediumKind::Blank => "the tape is blank: there is nothing to erase".to_string(),
                _ => "File 0 is already EMPTY, which is what the short erase leaves: nothing to \
                      erase (--long erases the whole medium)"
                    .to_string(),
            });
            report.outcome = EraseOutcome::NothingToErase;
            return Ok(report);
        }
        report.notes.push(format!(
            "the tape reads {}, but the catalog still has {} on this cartridge, given up and \
             never recorded erased (an erase by hand, or one whose record did not finish): \
             the {} erase runs again, so that what is recorded is an erase this command made \
             and read back",
            match report.medium {
                MediumKind::Blank => "blank",
                _ => "EMPTY",
            },
            owed.iter()
                .map(|l| format!("volume \"{l}\""))
                .collect::<Vec<_>>()
                .join(", "),
            opts.mode.as_str()
        ));
    }

    // ── 2. cross-check the catalog ──
    // From here every refusal follows the facts it rests on, shown once
    // (ADR-0012 item 216), whether or not stdin is a terminal.
    let checked = match cross_check(conn, device, &mut report, serial) {
        Ok(checked) => checked,
        Err(e) => {
            show(&report.lines());
            return Err(e);
        }
    };
    // What the erase would cost (ADR-0012 item 316): every volume found is
    // given up by now, so none counts as a copy; each version on the tape
    // that no OTHER copy counts for today is lost with it. Asked of a tape
    // with something on it, and shown with the facts, before the typed label.
    if !matches!(report.medium, MediumKind::Blank | MediumKind::Empty)
        && !checked.volumes.is_empty()
    {
        let mut lost = Vec::new();
        for v in &checked.volumes {
            for c in coverage::versions_with_no_other_copy(conn, v.id)? {
                lost.push(format!(
                    "unit \"{}\" v{} (volume {}) has no other copy that counts now: erasing \
                     this tape loses it",
                    c.unit_name, c.version, v.label
                ));
            }
        }
        if lost.is_empty() {
            lost.push(
                "every version in service on this tape has another copy that counts now"
                    .to_string(),
            );
        }
        // "A copy that counts" may be one an import put back in service.
        let erased: Vec<i64> = checked.volumes.iter().map(|v| v.id).collect();
        lost.extend(crate::destructive::the_import_in_doubt(conn, &erased)?);
        report.notes.extend(lost);
    }
    // Without the chip serial nothing proves afterwards that the cartridge
    // erased is the one identified, and nothing records it by serial (item
    // 51), so no erase runs. A dry run still reports what the tape is, with
    // no word to confirm it by.
    let sg = &before.capture.device_sg;
    if serial.is_none() {
        report.confirm_label = None;
        report.notes.push(format!(
            "the chip serial could not be read (the MAM read on {sg} failed): \
             `cartridge erase` refuses without it"
        ));
    }
    if opts.dry_run {
        report.outcome = EraseOutcome::WouldErase;
        return Ok(report);
    }
    show(&report.lines());
    let Some(serial) = serial else {
        return Err(TapectlError::Other(format!(
            "cartridge erase refused: the chip serial of the cartridge in {device} could not \
             be read (the MAM read on device_sg {sg} failed: sg permissions, sg3-utils not \
             installed, or a device_sg that is not this drive's). Without it nothing proves \
             after the erase that the cartridge erased is the one identified, and nothing \
             records it by serial. `tapectl volume identify --device {device}` shows what \
             the chip reports; `tapectl config check` checks the drive's device_sg. Nothing \
             was written."
        )));
    };
    // ADR-0012 item 341 (RX-5, RV3-1): `volume unretire` and `cartridge
    // unretire` find an erase that began and was never recorded by its
    // contact row (`destructive::volume::refuse_an_unrecorded_erase`), so no
    // erase writes without one. The row names the cartridge by its chip
    // serial; a cartridge the catalog holds by barcode alone (no serial) is
    // not named by it, so the row names the volume File 0's uuid resolved as
    // well. With no catalog cartridge for the serial, the cross-check found
    // at most that one volume.
    let unrecorded = |why: String| {
        TapectlError::Other(format!(
            "cartridge erase refused: {why}, and `volume unretire` and `cartridge unretire` \
             would not know of an erase that stopped part-way. Check the catalog (`tapectl db \
             fsck`) and run the command again. Nothing was written."
        ))
    };
    if guard.id().is_none() {
        return Err(unrecorded(
            "this contact with the tape could not be recorded in the catalog \
             (`cartridge_contacts`)"
                .to_string(),
        ));
    }
    if let [only] = checked.volumes.as_slice() {
        guard.record_volume_required(only.id).map_err(|e| {
            unrecorded(format!(
                "the volume to be erased (\"{}\") could not be recorded on this contact: {e}",
                only.label
            ))
        })?;
    }

    // ── 3. consent: the word read from the tape, typed ──
    // File 0's label, else the chip serial — always one, the serial now read.
    // The facts were shown above, so the consent gate shows none of its own.
    let word = report
        .confirm_label
        .clone()
        .unwrap_or_else(|| serial.to_string());
    // U7: the refusal names the word as what it is.
    let kind = if report.label().is_some() {
        crate::cli::consent::ExpectedWord::Label
    } else {
        crate::cli::consent::ExpectedWord::ChipSerial
    };
    crate::cli::consent::confirm_typed(
        &report.consent_action(),
        &[],
        &word,
        opts.confirm_label,
        kind,
    )?;

    // ── 4. erase ──
    let mut store = TapeStore::open(device, opts.block_size, 0)?;
    // The tape that was identified and consented to is the one still loaded:
    // File 0 reads exactly as it did. Cheap — one block at BOT.
    if read_file0(&mut store) != file0 {
        return Err(TapectlError::Other(format!(
            "cartridge erase refused: File 0 of the tape in {device} no longer reads as it did \
             when it was identified — a different cartridge may have been loaded. Nothing was \
             written. Run the command again to identify what is loaded now."
        )));
    }
    // ... and so is its chip. File 0 alone cannot show a swap between two
    // tapes it cannot read (or two too large to read whole): both compare
    // equal. The drive is held open read-write from here to the erase.
    let at_erase = chip();
    // The recheck row is what tells the unretires' guard that this erase
    // reached the point where it writes (ADR-0012 item 341, RX-5): with no
    // row, no write.
    if let Err(e) = guard.journal_mam_required(
        Operation::CartridgeErase,
        Hook::CartridgeEraseRecheck,
        &at_erase.capture,
    ) {
        return Err(unrecorded(format!(
            "the chip's re-read before the erase could not be recorded (`mam_journal`): {e}"
        )));
    }
    if at_erase.mam.serial.as_deref() != Some(serial) {
        return Err(TapectlError::Other(format!(
            "cartridge erase refused: the chip in {device} reported serial {serial} when the \
             tape was identified, and {} now, just before the erase — the cartridge loaded \
             may not be the one identified and consented to. Nothing was written. Run the \
             command again to identify what is loaded now.",
            match at_erase.mam.serial.as_deref() {
                Some(s) => format!("serial {s}"),
                None => "no serial (the chip could not be read)".to_string(),
            }
        )));
    }
    let erased = crate::progress::waited(
        || format!("{} erase of the tape in {device}", opts.mode.as_str()),
        || store.erase(opts.mode),
    );
    if let Err(e) = erased {
        return Err(TapectlError::EraseIncomplete(format!(
            "the {} erase of the tape in {device} failed part-way: {e}. The tape may be \
             partly erased, and nothing was recorded. Run `tapectl cartridge erase` again.",
            opts.mode.as_str()
        )));
    }
    drop(store);

    // ── 5. verify: File 0 blank, the chip unchanged ──
    // The tape has been written from here on: no failure may be read as
    // exit 2's "the tape untouched".
    let mut store = TapeStore::open_read(device, opts.block_size).map_err(|e| {
        TapectlError::EraseInconclusive(format!(
            "cartridge erase: the tape in {device} was erased ({}), but reopening it to read \
             it back failed: {e}. The erase is unverified and nothing was recorded. Check the \
             drive, then run `tapectl cartridge erase` again.",
            opts.mode.as_str()
        ))
    })?;
    let (after, _) =
        session::contact_report(&mut store, NO_EXPECTED_IDENTITY, NO_EXPECTED_IDENTITY, None);
    drop(store);
    let after_det = chip();
    guard.journal_mam(
        Operation::CartridgeErase,
        Hook::CartridgeEraseVerify,
        &after_det.capture,
    );
    let medium_after = match &after {
        ContactOutcome::Blank => Some(MediumKind::Blank),
        ContactOutcome::EmptyFileZero => Some(MediumKind::Empty),
        ContactOutcome::FileZeroUnreadable { .. } => Some(MediumKind::Unreadable),
        ContactOutcome::IdentityMismatch { found: None } => Some(MediumKind::Foreign),
        // Still reads as a tapectl tape after the erase: `verify_after`
        // refuses all of these as "File 0 still reads as recorded data".
        ContactOutcome::IdentityMismatch { found: Some(_) }
        | ContactOutcome::Matches
        | ContactOutcome::AlreadySealed { .. }
        | ContactOutcome::SealUnreadable { .. }
        | ContactOutcome::OtherLayout(_) => Some(MediumKind::Tapectl),
    };
    report.medium_after = medium_after;
    report.chip_serial_after = after_det.mam.serial.clone();
    verify_after(
        device,
        opts.mode,
        &after,
        Some(serial),
        after_det.mam.serial.as_deref(),
    )?;

    // ── 6. record ──
    let mut recorded = Recorded::default();
    let details = serde_json::json!({
        "mode": opts.mode.as_str(),
        "contact_id": guard.id(),
        "medium_before": report.medium,
        "file0_label": report.file0.as_ref().and_then(|f| f.label.clone()),
        "file0_uuid": report.file0.as_ref().and_then(|f| f.uuid.clone()),
        "volumes_erased": checked.volumes.iter().map(|v| v.label.clone()).collect::<Vec<_>>(),
    })
    .to_string();
    let r = record(
        conn,
        &checked,
        Some(serial),
        before,
        drive_gen,
        &details,
        &mut recorded,
    );
    match r {
        Ok(cartridge_id) => {
            if let Some(id) = cartridge_id {
                guard.record_cartridge(id);
            }
            report.recorded = Some(recorded);
        }
        Err(e) => {
            // ADR-0012 2026-10-07 item 33: the erase stands; say which step
            // did not finish and what finishes it. Issue #537: for a volume
            // on the cartridge, that is this command again: the tape then
            // reads EMPTY and the catalog still owes the record, so the
            // erase runs again, is read back and is recorded, and `volume
            // init` takes it as the proof
            // `cartridge mark-erased` would not leave.
            let owed = checked.volumes.iter().any(|v| v.status != "erased");
            let finish = if owed {
                format!(
                    "To record it, run `tapectl cartridge erase --device {device} \
                     --confirm-label {serial}` again: the tape reads EMPTY and the catalog still \
                     owes the record, so the erase runs again, is read back and is recorded."
                )
            } else {
                "Nothing in the catalog is owed this erase but the cartridge's own record: \
                 `volume init` registers it when it is next written, with `--force` (an EMPTY \
                 File 0 nothing recorded is no proof of an erase)."
                    .to_string()
            };
            report.warnings.push(format!(
                "warning: the tape is erased and verified, but recording it in the catalog did \
                 not finish: {e}. Nothing was changed in the catalog. {finish}"
            ));
        }
    }
    report.outcome = EraseOutcome::Erased;
    Ok(report)
}

/// Step 5's verdict: `Ok` only when File 0 reads as the erase leaves it and
/// the chip serial is unchanged.
fn verify_after(
    device: &str,
    mode: EraseMode,
    after: &ContactOutcome,
    serial_before: Option<&str>,
    serial_after: Option<&str>,
) -> Result<()> {
    // Short: EMPTY (or blank); long: blank only.
    let file0_ok = matches!(
        (mode, after),
        (_, ContactOutcome::Blank) | (EraseMode::Short, ContactOutcome::EmptyFileZero)
    );
    let file0_contradicts =
        !file0_ok && !matches!(after, ContactOutcome::FileZeroUnreadable { .. });
    if file0_contradicts {
        let what = match after {
            ContactOutcome::EmptyFileZero => {
                "File 0 is EMPTY, not blank, after a long erase".into()
            }
            other => format!("File 0 still reads as recorded data ({other:?})"),
        };
        return Err(TapectlError::EraseVerifyFailed(format!(
            "cartridge erase: the drive reported the {} erase done, but reading the tape in \
             {device} back says otherwise: {what}. Nothing was recorded. Check the drive (a \
             cleaning cartridge, its log pages), then run the erase again.",
            mode.as_str()
        )));
    }
    if let (Some(b), Some(a)) = (serial_before, serial_after) {
        if a != b {
            return Err(TapectlError::EraseVerifyFailed(format!(
                "cartridge erase: the chip in {device} reported serial {b} before the erase and \
                 {a} after it — the cartridge in the drive is not the one identified. Nothing \
                 was recorded. Load {b} and run `tapectl cartridge erase` again; `tapectl \
                 volume identify` says what the tape now in the drive holds."
            )));
        }
    }
    if let ContactOutcome::FileZeroUnreadable { error } = after {
        return Err(TapectlError::EraseInconclusive(format!(
            "cartridge erase: the {} erase ran, but File 0 of the tape in {device} could not \
             be read back ({error}) and the tape does not prove itself blank. The erase is \
             unverified and nothing was recorded. Run `tapectl cartridge erase` again.",
            mode.as_str()
        )));
    }
    if serial_before.is_some() != serial_after.is_some() {
        return Err(TapectlError::EraseInconclusive(format!(
            "cartridge erase: the chip serial could not be compared ({} before the erase, {} \
             after it), so the cartridge erased cannot be proved to be the one identified. \
             Nothing was recorded. Run `tapectl cartridge erase` again.",
            serial_before.unwrap_or("none"),
            serial_after.unwrap_or("none")
        )));
    }
    Ok(())
}

/// Step 6, in one transaction: the cartridge (registered by its chip serial
/// if the catalog did not know it), its given-up volumes marked `erased`,
/// one `erased` event. Returns the cartridge's id when there is one.
fn record(
    conn: &Connection,
    checked: &CrossChecked,
    serial: Option<&str>,
    before: &Detected,
    drive_gen: crate::media::Generation,
    details: &str,
    recorded: &mut Recorded,
) -> Result<Option<i64>> {
    // ADR-0012 item 331: every status below is written only over the status
    // the cross-check read before the erase (`crate::destructive::
    // restate_status`). A row another command changed since is an `Err`
    // that drops this transaction, nothing in it written, and the caller
    // reports it as a warning that the catalog was not updated, as any
    // record that did not finish: the erase stands
    // (`ErasedBy::TheErase`, `IfTheRowChanged::WarnAfterTheErase`).
    crate::destructive::before_the_commit();
    // IMMEDIATE (`db::busy` rule 2, finding T2): the serial-less and
    // unknown-cartridge paths below read first (`record_medium_serial`,
    // `register_from_chip`), and a DEFERRED transaction that read, then
    // lost the write lock to another commit, fails at once
    // (SQLITE_BUSY_SNAPSHOT) after a real erase.
    let tx = crate::db::busy::immediate_tx(conn)?;
    let erased_volumes: Vec<(i64, &str)> = checked
        .volumes
        .iter()
        .filter(|v| v.status != "erased")
        .map(|v| (v.id, v.status.as_str()))
        .collect();
    recorded.volumes_erased = checked
        .volumes
        .iter()
        .filter(|v| v.status != "erased")
        .map(|v| v.label.clone())
        .collect();
    let cartridge = match (&checked.cartridge, serial) {
        (Some(row), _) => {
            // A row matched by the operator's claim learns the chip's serial
            // now, once — the same writer `volume init` uses.
            if row.serial_number.is_none() {
                if let Some(s) = serial {
                    binding::record_medium_serial(&tx, row.id, &row.barcode, s)?;
                }
            }
            Some((row.id, row.barcode.clone(), row.status.clone()))
        }
        (None, Some(s)) => {
            let (generation, _) = media_detect::resolve_media(before, None, None, drive_gen)?;
            let id = binding::register_from_chip(&tx, s, generation, &before.mam, "available")?;
            recorded.registered = true;
            Some((id, s.to_string(), "available".to_string()))
        }
        (None, None) => None,
    };
    let id = match cartridge {
        Some((id, barcode, prior)) => {
            // Erasing a medium declared unfit does not make it fit
            // (ADR-0011): `retired_permanent` stays.
            let new_status = if prior == "retired_permanent" {
                prior.clone()
            } else {
                "available".to_string()
            };
            crate::destructive::record_cartridge_erased(
                &tx,
                crate::destructive::ErasedBy::TheErase,
                (id, &barcode, &prior),
                &erased_volumes,
                &new_status,
                Some(details),
            )?;
            recorded.cartridge = Some(barcode);
            recorded.cartridge_status = Some(new_status);
            Some(id)
        }
        None => {
            for (vid, label, read) in checked
                .volumes
                .iter()
                .filter(|v| v.status != "erased")
                .map(|v| (v.id, v.label.as_str(), v.status.as_str()))
            {
                crate::destructive::restate_status(
                    &tx,
                    &format!("record volume \"{label}\" erased"),
                    (
                        crate::destructive::StatusTable::Volumes,
                        vid,
                        &format!("volume \"{label}\""),
                    ),
                    read,
                    "erased",
                    crate::destructive::IfTheRowChanged::WarnAfterTheErase,
                )?;
                crate::db::events::log_event(
                    &tx,
                    "volume",
                    vid,
                    Some(label),
                    "erased",
                    Some("status"),
                    Some("retired"),
                    Some("erased"),
                    Some(details),
                    None,
                )?;
            }
            None
        }
    };
    tx.commit()?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    //! Every step on the in-memory tape (`FakeTape` under the real
    //! `TapeStore`, installed through `store::injected`), with the chip
    //! answered by the test: every refusal leaves the tape untouched and the
    //! catalog unchanged; an erase is verified by reading back, never by the
    //! drive's word; and the records land by value.
    use super::*;
    use crate::error::ErrorContract;
    use crate::store::injected::InjectedDrive;
    use crate::store::OpenMode;
    use crate::tape::drive_identity::DriveIdentity;
    use crate::tape::fake::{FakeTape, Op};
    use crate::tape::mam::{MamCapture, MamInfo};
    use crate::tape::media_detect::DetectSource;
    use crate::volume::layout;

    const BS: usize = 4096;
    const DEVICE: &str = "/nonexistent/tapectl-erase-nst";
    const SERIAL: &str = "EW7VWMVKF6";
    const UUID: &str = "11111111-2222-3333-4444-555555555555";

    fn config() -> Config {
        let mut config = Config::default();
        config.backends.lto.push(crate::config::LtoBackendConfig {
            name: "lto6".into(),
            device_tape: DEVICE.into(),
            device_sg: "/nonexistent/tapectl-erase-sg".into(),
            generation: "LTO-6".into(),
            capacity_override: None,
            fill_ceiling: 1.0,
            enospc_buffer: "0".into(),
            post_warning_bytes: None,
        });
        config
    }

    fn pad(mut b: Vec<u8>) -> Vec<u8> {
        b.resize(b.len().div_ceil(BS) * BS, 0);
        b
    }

    /// A sealed volume `label` of tapectl's (uuid [`UUID`]): File 0, guide,
    /// RESTORE.sh, front index, one slice, the seal marker — from the write
    /// path's own generators.
    fn sealed_tape(label: &str) -> FakeTape {
        let id_thunk = layout::generate_file0(&layout::File0Params {
            label,
            uuid: UUID,
            media_type: "LTO-6",
            tapectl_version: "1.0.0",
            nominal_capacity: 2_500_000_000_000,
            mam_capacity: 2_400_000_000_000,
            total_files: 6,
            mam_manufacturer: "TESTCO",
            mam_serial: SERIAL,
            mam_length: 846,
            mam_loads: 7,
            created_at: "2026-10-01T00:00:00Z",
            cartridge_identity_source: Some("mam"),
        })
        .into_bytes();
        let h = "0".repeat(64);
        let mut files = Vec::new();
        for (position, type_label, size) in [
            (0, "id_thunk", Some(id_thunk.len() as u64)),
            (1, "system_guide", Some(10)),
            (2, "restore_sh", Some(10)),
            (3, "front_index", None),
            (4, "data_slice", Some(1000)),
            (5, "seal_marker", None),
        ] {
            files.push(layout::FrontIndexFile {
                position,
                type_label,
                size_bytes: size,
                sha256_encrypted: size.map(|_| h.clone()),
            });
        }
        let fi = layout::generate_front_index(label, &files).into_bytes();
        let seal = layout::generate_seal_marker(label, 6, &h, &files).into_bytes();
        FakeTape::with_files(
            vec![
                pad(id_thunk),
                pad(b"guide".to_vec()),
                pad(b"#!/bin/sh".to_vec()),
                pad(fi),
                pad(vec![7u8; 1000]),
                pad(seal),
            ],
            BS,
        )
    }

    fn detected(serial: Option<&str>) -> Detected {
        Detected {
            generation: crate::media::Generation::parse("LTO-6"),
            code: Some(0x5a),
            source: DetectSource::MamMedium,
            mam: MamInfo {
                serial: serial.map(str::to_string),
                load_count: Some(8),
                manufacturer: Some("TESTCO".into()),
                ..MamInfo::default()
            },
            capture: MamCapture {
                captured_at: "2026-10-12 00:00:00".into(),
                device_sg: "/nonexistent/tapectl-erase-sg".into(),
                stdout: Some(Vec::new()),
                ..MamCapture::default()
            },
        }
    }

    /// Finding T2, busy.rs rule 2: the record of a medium the catalog does
    /// not know starts with a read (`register_from_chip`). Another command
    /// holding the write lock for 300 ms, well inside `busy_timeout`, must
    /// be waited out, not fail the record at once after the erase.
    #[test]
    fn the_record_waits_out_a_writer_instead_of_failing_after_the_erase() {
        let record_unknown = |hold: Option<std::time::Duration>| {
            let tmp = tempfile::TempDir::new().unwrap();
            let db_file = tmp.path().join("tapectl.db");
            let conn = crate::db::open(&db_file).unwrap();
            let holder = hold.map(|hold| {
                let path = db_file.clone();
                let (ready, held) = std::sync::mpsc::channel();
                let h = std::thread::spawn(move || {
                    let c = Connection::open(&path).unwrap();
                    c.execute_batch("BEGIN IMMEDIATE").unwrap();
                    c.execute(
                        "INSERT INTO tenants (name, is_operator, status) \
                         VALUES ('holder', 0, 'active')",
                        [],
                    )
                    .unwrap();
                    ready.send(()).unwrap();
                    std::thread::sleep(hold);
                    c.execute_batch("COMMIT").unwrap();
                });
                held.recv().unwrap();
                h
            });
            let checked = CrossChecked {
                cartridge: None,
                volumes: Vec::new(),
                _locks: Vec::new(),
            };
            let mut recorded = Recorded::default();
            let r = record(
                &conn,
                &checked,
                Some(SERIAL),
                &detected(Some(SERIAL)),
                crate::media::Generation::parse("LTO-6").unwrap(),
                "test",
                &mut recorded,
            );
            if let Some(h) = holder {
                h.join().unwrap();
            }
            r
        };
        // Positive control: with no other writer the same call records.
        assert!(record_unknown(None).unwrap().is_some());
        let r = record_unknown(Some(std::time::Duration::from_millis(300)));
        assert!(r.is_ok(), "the record waits for the lock: {r:?}");
    }

    fn opts(mode: EraseMode, confirm: Option<&str>, dry_run: bool) -> EraseOptions<'_> {
        EraseOptions {
            mode,
            confirm_label: confirm,
            dry_run,
            block_size: BS,
        }
    }

    /// Run the erase over `fake`, the chip answering `serials` in turn (the
    /// last one repeated).
    fn run(
        conn: &Connection,
        fake: &FakeTape,
        o: EraseOptions<'_>,
        serials: &[Option<&str>],
    ) -> Result<EraseReport> {
        run_with(conn, fake, o, serials, None)
    }

    /// [`run`], the chip also reporting `life_written_mib` MiB ever written.
    fn run_with(
        conn: &Connection,
        fake: &FakeTape,
        o: EraseOptions<'_>,
        serials: &[Option<&str>],
        life_written_mib: Option<i64>,
    ) -> Result<EraseReport> {
        run_showing(conn, fake, o, serials, life_written_mib).0
    }

    /// [`run_with`], with every block of facts the erase showed, in order.
    fn run_showing(
        conn: &Connection,
        fake: &FakeTape,
        o: EraseOptions<'_>,
        serials: &[Option<&str>],
        life_written_mib: Option<i64>,
    ) -> (Result<EraseReport>, Vec<Vec<String>>) {
        let _drive = InjectedDrive::install(fake);
        let mut reads: std::collections::VecDeque<Option<&str>> = serials.iter().copied().collect();
        let mut last = serials[0];
        let mut chip = || {
            if let Some(s) = reads.pop_front() {
                last = s;
            }
            let mut d = detected(last);
            d.mam.life_written_mib_raw = life_written_mib;
            d
        };
        let config = config();
        let mut slot = ContactSlot::empty().with_drive_identity(DriveIdentity {
            serial: Some("HUJ808A5L4".into()),
            vendor: Some("HP".into()),
            model: Some("Ultrium 6-SCSI".into()),
            firmware_rev: Some("35GD".into()),
        });
        let mut shown: Vec<Vec<String>> = Vec::new();
        let r = erase_with_showing(
            conn,
            &config,
            DEVICE,
            o,
            &mut slot,
            &mut chip,
            &mut |facts| shown.push(facts.to_vec()),
        );
        (slot.finish_result(r), shown)
    }

    fn exit_code(e: TapectlError) -> i32 {
        ErrorContract::Erase.exit_code(&anyhow::Error::from(e))
    }

    fn writes(fake: &FakeTape) -> Vec<Op> {
        fake.ops()
            .into_iter()
            .filter(|op| matches!(op, Op::Write(_) | Op::Erase(_)))
            .collect()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn contact(conn: &Connection) -> (String, Option<String>, Option<i64>) {
        conn.query_row(
            "SELECT operation, outcome, cartridge_id FROM cartridge_contacts
             ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    fn add_volume(conn: &Connection, label: &str, uuid: &str, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES (?1, ?2, 'lto', 'lto6', 'LTO-6', 2500000000000, ?3)",
            params![label, uuid, status],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn add_cartridge(conn: &Connection, barcode: &str, serial: &str, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status, serial_number)
             VALUES (?1, 'LTO-6', 2500000000000, ?2, ?3)",
            params![barcode, status, serial],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// A cartridge row bound by barcode alone, as `volume write` makes one
    /// (no `serial_number`).
    fn add_cartridge_without_serial(conn: &Connection, barcode: &str, status: &str) -> i64 {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES (?1, 'LTO-6', 2500000000000, ?2)",
            params![barcode, status],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn mount(conn: &Connection, cartridge: i64, volume: i64) {
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (?1, ?2)",
            params![cartridge, volume],
        )
        .unwrap();
    }

    fn status_of(conn: &Connection, table: &str, id: i64) -> String {
        conn.query_row(
            &format!("SELECT status FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The handoff's case: a sealed volume of a catalog that no longer
    /// exists, on a cartridge this catalog has never seen. Identified,
    /// confirmed by the label File 0 carries, short-erased, read back EMPTY
    /// with the chip unchanged, and recorded: the cartridge registered by
    /// its serial as available, one `erased` event, one `cartridge erase`
    /// contact naming it, all three chip reads journalled against it.
    #[test]
    fn an_unknown_sealed_tape_is_identified_erased_verified_and_recorded() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("erased");

        assert_eq!(report.outcome, EraseOutcome::Erased);
        assert_eq!(report.medium, MediumKind::Tapectl);
        let f = report.file0.as_ref().unwrap();
        assert_eq!(f.label.as_deref(), Some("L6-0001"));
        assert_eq!(f.uuid.as_deref(), Some(UUID));
        assert_eq!(f.layout_version, Some(3));
        assert_eq!(f.tapectl_version.as_deref(), Some("1.0.0"));
        assert_eq!(f.created_at.as_deref(), Some("2026-10-01T00:00:00Z"));
        assert_eq!(f.load_count_at_write, Some(7));
        let seal = report.sealed.as_ref().expect("the seal was read");
        assert_eq!((seal.position, seal.volume.as_str()), (5, "L6-0001"));
        assert_eq!(seal.front_index_files, 6);
        assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
        assert_eq!(report.medium_after, Some(MediumKind::Empty));
        assert_eq!(report.chip_serial_after.as_deref(), Some(SERIAL));
        assert!(
            report.lines().iter().any(|l| l.contains("SEALED")),
            "{:?}",
            report.lines()
        );

        // The tape: one filemark at BOT and nothing after it.
        assert_eq!(fake.state().files, vec![Vec::<u8>::new()]);
        assert_eq!(writes(&fake), vec![Op::Write(0)]);
        assert_eq!(
            fake.opens(),
            vec![OpenMode::ReadOnly, OpenMode::ReadWrite, OpenMode::ReadOnly],
            "identify read-only, erase read-write, verify read-only"
        );

        // The records.
        let (id, barcode, status): (i64, String, String) = conn
            .query_row(
                "SELECT id, barcode, status FROM cartridges WHERE serial_number = ?1",
                [SERIAL],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("registered by its chip serial");
        assert_eq!((barcode.as_str(), status.as_str()), (SERIAL, "available"));
        let details: String = conn
            .query_row(
                "SELECT details FROM events WHERE entity_type = 'cartridge' AND action = 'erased'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(details.contains("\"mode\":\"short\""), "{details}");
        assert!(details.contains("L6-0001"), "{details}");
        let (op, outcome, cartridge) = contact(&conn);
        assert_eq!(op, "cartridge erase");
        assert_eq!(outcome.as_deref(), Some("ok"));
        assert_eq!(
            cartridge,
            Some(id),
            "the contact names the cartridge it registered"
        );
        let hooks: Vec<String> = conn
            .prepare("SELECT hook FROM mam_journal ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            hooks,
            vec![
                "cartridge_erase",
                "cartridge_erase_recheck",
                "cartridge_erase_verify"
            ]
        );
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM mam_journal WHERE contact_id IS NULL"
            ),
            0,
            "every read names the contact"
        );
    }

    /// `--dry-run` identifies and cross-checks, then stops: the report and
    /// the word to confirm with, the tape never opened read-write, nothing
    /// recorded but the contact.
    #[test]
    fn a_dry_run_reports_and_touches_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let before = fake.state().files.clone();
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run succeeds");
        assert_eq!(report.outcome, EraseOutcome::WouldErase);
        assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
        assert_eq!(fake.state().files, before);
        assert!(writes(&fake).is_empty());
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0);
        assert_eq!(contact(&conn).0, "cartridge erase");
    }

    /// Issue #460: a tape whose seal will not read is still identified as
    /// the tapectl tape File 0 says it is -- the label is still the consent
    /// word -- and the report says plainly that whether it is sealed is not
    /// known, instead of showing it as unsealed (or as sealed with a time it
    /// never read).
    #[test]
    fn a_tape_whose_seal_will_not_read_is_identified_and_says_so() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        fake.state().unreadable = vec![5];
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run succeeds");
        assert_eq!(report.medium, MediumKind::Tapectl);
        assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
        assert!(report.sealed.is_none(), "no seal was read");
        let detail = report.detail.as_deref().expect("said, not guessed");
        assert!(
            detail.contains("seal marker could not be read") && detail.contains("not known"),
            "{detail}"
        );
    }

    /// The consent is the label the tape carries: a different one refuses
    /// (exit 2) before the drive is opened read-write.
    #[test]
    fn a_label_that_does_not_match_the_tape_refuses_and_touches_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let before = fake.state().files.clone();
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0002"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
        assert_eq!(exit_code(err), 2);
        assert_eq!(fake.state().files, before);
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(contact(&conn).1.as_deref(), Some("failed"));
    }

    /// Unattended with no `--confirm-label` (a test's stdin is never a
    /// terminal): refused, naming the flag and the word.
    #[test]
    fn no_confirmation_refuses_and_names_the_label() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("--confirm-label L6-0001"), "{err}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
    }

    /// A volume the catalog counts as a live copy — found by File 0's uuid
    /// — is refused, naming `volume retire`, with or without `--dry-run`.
    #[test]
    fn a_live_copy_found_by_uuid_is_refused_naming_volume_retire() {
        let conn = crate::db::open_memory().unwrap();
        add_volume(&conn, "L6-0001", UUID, "sealed");
        let fake = sealed_tape("L6-0001");
        for dry_run in [true, false] {
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), dry_run),
                &[Some(SERIAL)],
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("tapectl volume retire L6-0001"), "{msg}");
            assert!(msg.contains("live copy"), "{msg}");
            assert_eq!(exit_code(err), 2);
        }
        assert!(writes(&fake).is_empty());
    }

    /// r33: `cartridge erase` needs no line of its own for a version a
    /// rebuild marked on the tape. It erases only volumes already given up,
    /// and a live volume with an open mark is refused as any live volume is:
    /// the mark is asked about where the volume is given up.
    #[test]
    fn a_live_volume_with_an_open_version_conflict_is_refused_as_today() {
        let conn = crate::db::open_memory().unwrap();
        let v = add_volume(&conn, "L6-0001", UUID, "sealed");
        crate::volume::rebuild::mark_for_test(&conn, "L6-0001", "differ");
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("tapectl volume retire L6-0001"), "{msg}");
        assert!(msg.contains("live copy"), "{msg}");
        assert!(writes(&fake).is_empty());
        let open = crate::volume::rebuild::version_conflicts_pending(&conn, Some(v)).unwrap();
        assert_eq!(open.len(), 1, "the mark is still open: {open:?}");
    }

    /// ... and so is one found only through the chip: a volume of a
    /// DIFFERENT uuid mounted on the cartridge the serial names. Not only
    /// copies: an `initialized` volume mid-write, or an `active` import, is
    /// not given up either.
    #[test]
    fn a_volume_the_catalog_still_holds_on_this_cartridge_is_refused() {
        for status in ["sealed", "initialized", "active"] {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge(&conn, "L6-0009", SERIAL, "in_use");
            let v = add_volume(&conn, "L6-0009", "other-uuid", status);
            mount(&conn, c, v);
            let fake = sealed_tape("L6-0001");
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("tapectl volume retire L6-0009"),
                "{status}: {msg}"
            );
            assert!(msg.contains("chip serial"), "{status}: {msg}");
            assert!(writes(&fake).is_empty(), "{status}");
        }
    }

    /// A RETIRED volume on a known cartridge: erased, and recorded the way
    /// `cartridge mark-erased` records it — the volume `erased`, the mount
    /// closed, the cartridge `available`.
    #[test]
    fn a_retired_volume_is_erased_and_marked_erased_like_mark_erased() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("a retired volume may be erased");
        let r = report.recorded.expect("recorded");
        assert_eq!(r.volumes_erased, vec!["L6-0001".to_string()]);
        assert!(!r.registered);
        assert_eq!(status_of(&conn, "volumes", v), "erased");
        assert_eq!(status_of(&conn, "cartridges", c), "available");
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM cartridge_volumes WHERE unmounted_at IS NULL"
            ),
            0
        );
        assert_eq!(contact(&conn).2, Some(c));
    }

    /// Issue #650 D4 (ADR-0012 item 345): the volume an erase records on
    /// its contact (item 341's RX-5 stamp) is the volume its health reading
    /// names too.
    #[test]
    fn an_erase_names_its_volume_on_its_contact_and_its_reading() {
        use crate::tape::log_pages::tests::FixtureSource;
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let _drive = InjectedDrive::install(&fake);
        let src = std::cell::RefCell::new(FixtureSource::default());
        let mut slot = ContactSlot::empty()
            .with_drive_identity(DriveIdentity {
                serial: Some("HUJ808A5L4".into()),
                ..DriveIdentity::default()
            })
            .with_log_source(&src);
        let mut chip = || detected(Some(SERIAL));
        let r = erase_with(
            &conn,
            &config(),
            DEVICE,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &mut slot,
            &mut chip,
        );
        slot.finish_result(r)
            .expect("a retired volume may be erased");
        let contact: Option<i64> = conn
            .query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(contact, Some(v), "positive control: the contact names it");
        let reading: Option<i64> = conn
            .query_row("SELECT volume_id FROM health_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(reading, Some(v), "the reading names the volume erased");
    }

    /// Issue #650 D5 (ADR-0012 item 345): every contact takes its
    /// "contact-open" and "health-sweep" phases; `cartridge erase` took
    /// neither.
    #[test]
    fn an_erase_takes_its_open_and_sweep_phases() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let (r, started) = crate::progress::phases_started_in(|| {
            run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
        });
        r.expect("positive control: a retired volume may be erased");
        let n = |p: &str| started.iter().filter(|s| *s == p).count();
        assert_eq!(
            (n("contact-open"), n("health-sweep")),
            (1, 1),
            "cartridge erase: {started:?}"
        );
    }

    /// ADR-0012 item 331: the record step writes each status only over the
    /// status the cross-check read before the erase. A row another command
    /// changed in the meantime is not a reversal of the erase, which cannot
    /// be undone, and not exit 2: the erase stands, reported done, with a
    /// warning that the catalog was not updated, and nothing of the record
    /// is written. Here the cartridge was put back in use between the
    /// identification and the record (as `volume unretire` does); the
    /// volume's own row changed is the second case.
    #[test]
    fn a_row_changed_before_the_record_is_a_warning_and_the_erase_stands() {
        for (race, cartridge_after, volume_after, row) in [
            (
                "UPDATE cartridges SET status = 'in_use' WHERE barcode = 'L6-0001'",
                "in_use",
                "retired",
                "cartridge \"L6-0001\" (the cartridges row",
            ),
            (
                "UPDATE volumes SET status = 'sealed' WHERE label = 'L6-0001'",
                "pending_erase",
                "sealed",
                "volume \"L6-0001\" (the volumes row",
            ),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let db_file = tmp.path().join("tapectl.db");
            let conn = crate::db::open(&db_file).unwrap();
            let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
            let v = add_volume(&conn, "L6-0001", UUID, "retired");
            mount(&conn, c, v);
            let events_before = count(&conn, "SELECT COUNT(*) FROM events");
            crate::destructive::BEFORE_THE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let other = crate::db::open(&db_file).unwrap();
                    assert_eq!(other.execute(race, []).unwrap(), 1, "the race ran");
                }));
            });
            let fake = sealed_tape("L6-0001");
            let run = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            );
            crate::destructive::BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
            let report = run.expect("the erase stands: exit 0, never 2");
            assert_eq!(report.outcome, EraseOutcome::Erased);
            assert_eq!(writes(&fake), vec![Op::Write(0)], "the tape was erased");
            assert_eq!(report.medium_after, Some(MediumKind::Empty));
            assert!(report.recorded.is_none(), "nothing recorded");
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            let warning = &report.warnings[0];
            assert!(
                warning.starts_with(
                    "warning: the tape is erased and verified, but recording it in the catalog \
                     did not finish: cannot record cartridge \"L6-0001\" erased: the row \
                     changed since the question was answered."
                ) && warning.contains(row)
                    && warning.contains("Nothing was changed in the catalog.")
                    && warning.contains("tapectl cartridge erase --device"),
                "{warning}"
            );
            assert_eq!(status_of(&conn, "cartridges", c), cartridge_after);
            assert_eq!(status_of(&conn, "volumes", v), volume_after);
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM cartridge_volumes WHERE unmounted_at IS NULL"
                ),
                1,
                "the mount stays open"
            );
            assert_eq!(
                count(&conn, "SELECT COUNT(*) FROM events"),
                events_before,
                "no erased event"
            );
        }
    }

    /// #606 R-2: erasing a KNOWN cartridge records, for each volume it held,
    /// an audit row naming the volume and the status it had, as the unknown
    /// cartridge's branch and `cartridge retire` already do. Before, only the
    /// cartridge's row was written, and the volume's old status was recorded
    /// nowhere.
    #[test]
    fn erasing_a_known_cartridge_logs_each_volume_with_its_old_status() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("a retired volume may be erased");
        let rows: Vec<(String, String, String, String, String, String)> = conn
            .prepare(
                "SELECT action, entity_label, field, old_value, new_value, details
                 FROM events WHERE entity_type = 'volume' AND entity_id = ?1",
            )
            .unwrap()
            .query_map(params![v], |r| {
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
        assert_eq!(
            (action.as_str(), label.as_str(), field.as_str()),
            ("erased", "L6-0001", "status")
        );
        assert_eq!((old.as_str(), new.as_str()), ("retired", "erased"));
        assert!(
            details.contains("\"mode\""),
            "the erase's own record: {details}"
        );
    }

    /// A `retired_permanent` cartridge may be erased — before it leaves the
    /// operator's hands — and stays retired: erasing a medium declared unfit
    /// does not make it fit (ADR-0011).
    #[test]
    fn a_retired_permanent_cartridge_is_erased_and_stays_retired() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "retired_permanent");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Long, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("erased");
        assert_eq!(report.medium_after, Some(MediumKind::Blank));
        assert_eq!(status_of(&conn, "cartridges", c), "retired_permanent");
        assert_eq!(status_of(&conn, "volumes", v), "erased");
        assert!(
            fake.state().files.is_empty(),
            "the long erase leaves nothing"
        );
    }

    /// File 0 names a volume the catalog has on ANOTHER cartridge (its
    /// recorded serial is not the chip's): a contradiction, refused.
    #[test]
    fn a_tape_the_catalog_places_on_another_cartridge_is_refused() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0007", "OTHERSERIAL", "in_use");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("disagree"), "{err}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
    }

    /// Review 16 TC-1: File 0's uuid names a given-up volume the catalog has
    /// mounted on a cartridge row with no serial at all, and the chip's
    /// serial is one no row carries. That row IS the cartridge (the same
    /// proof item 365 Q8 takes for teaching a bound row its serial): the
    /// erase teaches it the serial and frees it, and registers no second row
    /// for the one cartridge.
    #[test]
    fn a_given_up_volume_on_a_serial_less_row_frees_that_row_and_registers_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("a retired volume may be erased");
        let r = report.recorded.expect("recorded");
        assert!(!r.registered, "no second row for the one cartridge");
        assert_eq!(r.cartridge.as_deref(), Some("STICKER1"));
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 1);
        assert_eq!(status_of(&conn, "volumes", v), "erased");
        assert_eq!(status_of(&conn, "cartridges", c), "available");
        let learned: Option<String> = conn
            .query_row(
                "SELECT serial_number FROM cartridges WHERE id = ?1",
                [c],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(learned.as_deref(), Some(SERIAL));
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM cartridge_volumes WHERE unmounted_at IS NULL"
            ),
            0
        );
        assert_eq!(contact(&conn).2, Some(c));
    }

    /// Review 16 TC-1 (verdict): the serial-less row carries an operator's
    /// claim that is not the chip's serial. Teaching it the serial would be
    /// refused after the erase, so the erase refuses before it, untouched.
    #[test]
    fn a_serial_less_row_whose_claim_is_not_the_chips_serial_refuses_before_the_erase() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
        conn.execute(
            "UPDATE cartridges SET operator_serial = 'CLAIMED9' WHERE id = ?1",
            params![c],
        )
        .unwrap();
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect_err("a contradicted claim refuses");
        let msg = err.to_string();
        assert!(msg.contains("cartridge erase refused"), "{msg}");
        assert!(msg.contains("STICKER1"), "{msg}");
        assert!(msg.contains("CLAIMED9"), "{msg}");
        assert!(
            msg.contains(&format!(
                "tapectl cartridge edit STICKER1 --serial {SERIAL}"
            )),
            "{msg}"
        );
        assert!(msg.contains("Nothing was written"), "{msg}");
        // The second case has its way out too: the assertion is right, and
        // the cartridge to erase is the one the catalog means.
        assert!(
            msg.contains("load STICKER1 itself (`tapectl cartridge info STICKER1`"),
            "{msg}"
        );
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
        assert_eq!(status_of(&conn, "volumes", v), "retired");
        assert_eq!(status_of(&conn, "cartridges", c), "pending_erase");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 1);
    }

    /// The claim refusal's two ways out, each followed to its end from the
    /// state the refusal is printed in. The assertion wrong: `cartridge edit
    /// STICKER1 --serial <the chip's>`, then the erase. The assertion right:
    /// the cartridge the catalog means is loaded (its chip reports the
    /// claimed serial), and the erase of that one goes through. Either way
    /// the one row learns its serial and is freed, and no second row is made.
    #[test]
    fn both_ways_out_of_a_contradicted_claim_end_in_the_erase() {
        for the_assertion_is_wrong in [true, false] {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
            conn.execute(
                "UPDATE cartridges SET operator_serial = 'CLAIMED9' WHERE id = ?1",
                params![c],
            )
            .unwrap();
            let v = add_volume(&conn, "L6-0001", UUID, "retired");
            mount(&conn, c, v);
            let fake = sealed_tape("L6-0001");
            let refused = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .expect_err("a contradicted claim refuses");
            assert!(refused.to_string().contains("CLAIMED9"), "{refused}");

            let chip = if the_assertion_is_wrong {
                crate::cli::cartridge::run(
                    &conn,
                    &Config::default(),
                    &crate::cli::cartridge::CartridgeCommands::Edit {
                        barcode: "STICKER1".into(),
                        generation: None,
                        serial: Some(SERIAL.into()),
                        capacity: None,
                    },
                    crate::cli::Globals {
                        yes: true,
                        ..crate::cli::Globals::default()
                    },
                )
                .unwrap_or_else(|e| panic!("the edit the refusal names: {e}"));
                SERIAL
            } else {
                "CLAIMED9"
            };
            let report = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(chip)],
            )
            .unwrap_or_else(|e| panic!("wrong={the_assertion_is_wrong}: {e}"));
            assert_eq!(report.outcome, EraseOutcome::Erased);
            let r = report.recorded.expect("recorded");
            assert!(!r.registered, "wrong={the_assertion_is_wrong}");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 1);
            assert_eq!(status_of(&conn, "volumes", v), "erased");
            assert_eq!(status_of(&conn, "cartridges", c), "available");
            let learned: Option<String> = conn
                .query_row(
                    "SELECT serial_number FROM cartridges WHERE id = ?1",
                    [c],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(learned.as_deref(), Some(chip));
            assert_eq!(
                count(
                    &conn,
                    "SELECT COUNT(*) FROM cartridge_volumes WHERE unmounted_at IS NULL"
                ),
                0
            );
        }
    }

    /// Review 16's second delta, item 7: the volume File 0 names is on a row
    /// whose claim is not the chip's serial, AND another row wears the serial
    /// as its barcode. The row the volume is on says which cartridge this
    /// is, so `cartridge edit <serial> --serial <serial>` is not offered
    /// here either: the relabel is, and it is followed. The erase then says
    /// the contradiction, whose two ways out
    /// `both_ways_out_of_a_contradicted_claim_end_in_the_erase` follows.
    #[test]
    fn a_contradicted_claim_beside_a_barcode_collision_never_offers_the_edit() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
        conn.execute(
            "UPDATE cartridges SET operator_serial = 'CLAIMED9' WHERE id = ?1",
            params![c],
        )
        .unwrap();
        add_cartridge_without_serial(&conn, SERIAL, "available");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let erase = || {
            run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
        };
        let msg = erase().expect_err("the collision refuses").to_string();
        assert!(msg.contains("BARCODE"), "{msg}");
        assert!(msg.contains("on cartridge STICKER1"), "{msg}");
        assert!(
            msg.contains(&format!(
                "`tapectl cartridge relabel {SERIAL} <new-barcode>`, then erase"
            )),
            "{msg}"
        );
        assert!(!msg.contains("cartridge edit"), "{msg}");
        assert!(writes(&fake).is_empty());

        crate::cli::cartridge::run(
            &conn,
            &Config::default(),
            &crate::cli::cartridge::CartridgeCommands::Relabel {
                barcode: SERIAL.into(),
                new_barcode: "SPARE-7".into(),
            },
            crate::cli::Globals {
                yes: true,
                ..crate::cli::Globals::default()
            },
        )
        .unwrap_or_else(|e| panic!("the relabel the refusal names: {e}"));
        let msg = erase().expect_err("then the claim refuses").to_string();
        assert!(msg.contains("CLAIMED9"), "{msg}");
        assert!(
            msg.contains(&format!(
                "`tapectl cartridge edit STICKER1 --serial {SERIAL}`"
            )),
            "{msg}"
        );
        assert!(writes(&fake).is_empty());
        assert_eq!(status_of(&conn, "volumes", v), "retired");
    }

    /// Review 16 TC-1: the adoption never makes a second row wear the chip's
    /// serial as its barcode's twin. Another row registered under the serial
    /// as its BARCODE still refuses, as it did before.
    ///
    /// Only one way out is named, and it is followed here to its end. The
    /// row File 0's volume is on IS this cartridge, so the other row's
    /// barcode is what is in the way: `cartridge relabel`, then the erase
    /// frees the right row and teaches it the serial. `cartridge edit
    /// <serial> --serial <serial>`, which the refusal names when no volume
    /// says which row the cartridge is, is not offered: the second half
    /// shows what it does here (the chip then finds the OTHER row, which the
    /// erase frees, and the row the volume is on stays bound).
    #[test]
    fn a_serial_less_row_is_not_adopted_past_another_row_wearing_the_serial_as_barcode() {
        let relabel = format!("`tapectl cartridge relabel {SERIAL} <new-barcode>`, then erase");
        let cartridge = |conn: &Connection, command: crate::cli::cartridge::CartridgeCommands| {
            crate::cli::cartridge::run(
                conn,
                &Config::default(),
                &command,
                crate::cli::Globals {
                    yes: true,
                    ..crate::cli::Globals::default()
                },
            )
        };
        let open_mounts = |conn: &Connection, cartridge: i64| {
            count(
                conn,
                &format!(
                    "SELECT COUNT(*) FROM cartridge_volumes
                     WHERE unmounted_at IS NULL AND cartridge_id = {cartridge}"
                ),
            )
        };

        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
        let other = add_cartridge_without_serial(&conn, SERIAL, "available");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect_err("the barcode collision still refuses");
        let msg = err.to_string();
        assert!(msg.contains("BARCODE"), "{msg}");
        assert!(msg.contains("on cartridge STICKER1"), "{msg}");
        assert!(msg.contains(&relabel), "{msg}");
        assert!(!msg.contains("cartridge edit"), "{msg}");
        assert!(msg.contains("Nothing was written"), "{msg}");
        assert!(writes(&fake).is_empty());

        // The way out, as printed.
        cartridge(
            &conn,
            crate::cli::cartridge::CartridgeCommands::Relabel {
                barcode: SERIAL.into(),
                new_barcode: "SPARE-7".into(),
            },
        )
        .unwrap_or_else(|e| panic!("the relabel the refusal names: {e}"));
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_or_else(|e| panic!("then erase: {e}"));
        assert_eq!(report.outcome, EraseOutcome::Erased);
        let r = report.recorded.expect("recorded");
        assert!(!r.registered);
        assert_eq!(r.cartridge.as_deref(), Some("STICKER1"));
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 2);
        assert_eq!(status_of(&conn, "volumes", v), "erased");
        assert_eq!(status_of(&conn, "cartridges", c), "available");
        assert_eq!(open_mounts(&conn, c), 0);
        let serials: Vec<(String, Option<String>)> = conn
            .prepare("SELECT barcode, serial_number FROM cartridges ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            serials,
            vec![
                ("STICKER1".to_string(), Some(SERIAL.to_string())),
                ("SPARE-7".to_string(), None)
            ]
        );
        let _ = other;

        // What the remedy that is NOT offered does in the same state.
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "STICKER1", "pending_erase");
        let other = add_cartridge_without_serial(&conn, SERIAL, "available");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let fake = sealed_tape("L6-0001");
        cartridge(
            &conn,
            crate::cli::cartridge::CartridgeCommands::Edit {
                barcode: SERIAL.into(),
                generation: None,
                serial: Some(SERIAL.into()),
                capacity: None,
            },
        )
        .unwrap();
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("the erase goes through, on the other row");
        assert_eq!(
            report.recorded.expect("recorded").cartridge.as_deref(),
            Some(SERIAL)
        );
        assert_eq!(status_of(&conn, "cartridges", other), "available");
        assert_eq!(
            (
                status_of(&conn, "cartridges", c).as_str(),
                open_mounts(&conn, c)
            ),
            ("pending_erase", 1),
            "the row the volume is on stays bound: why the edit is not offered here"
        );
    }

    /// A tape tapectl did not write is reported as such, and is confirmed by
    /// its chip serial — the only name it has.
    #[test]
    fn a_foreign_tape_is_reported_and_confirmed_by_its_chip_serial() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(vec![pad(b"tar archive, not ours".to_vec())], BS);
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains(SERIAL), "{err}");
        assert!(writes(&fake).is_empty());

        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), false),
            &[Some(SERIAL)],
        )
        .expect("erased");
        assert_eq!(report.medium, MediumKind::Foreign);
        assert!(
            report
                .detail
                .as_deref()
                .unwrap()
                .contains("not written by tapectl"),
            "{:?}",
            report.detail
        );
        assert_eq!(report.outcome, EraseOutcome::Erased);
    }

    /// A tape whose File 0 cannot be read and that is not provably blank
    /// (another block size, a medium error) is reported so, and confirmed
    /// by its chip serial.
    #[test]
    fn an_unreadable_tape_is_reported_and_confirmed_by_its_serial() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(vec![pad(vec![1u8; 10]), pad(vec![2u8; 10])], BS);
        fake.state().unreadable = vec![0];
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("dry run");
        assert_eq!(report.medium, MediumKind::Unreadable);
        assert_eq!(report.confirm_label.as_deref(), Some(SERIAL));
        assert!(report
            .detail
            .as_deref()
            .unwrap()
            .contains("not provably blank"));
    }

    /// ADR-0012 item 365 (Q2, review 15 G1-1): a tape whose File 0 gives no
    /// uuid, whose chip serial no cartridge row carries, while a cartridge
    /// row with no serial at all (bound by barcode) holds a volume the
    /// catalog has not given up, is refused, untouched: that tape may be it.
    /// The refusal names the row and `cartridge edit <barcode> --serial
    /// <chip>`. A given-up volume on such a row refuses nothing (the
    /// control), and nor does a row that carries a claimed serial.
    #[test]
    fn an_unreadable_tape_is_refused_while_a_serial_less_row_holds_a_live_volume() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge_without_serial(&conn, "L6-0003", "in_use");
        let v = add_volume(&conn, "L6-0003", UUID, "sealed");
        mount(&conn, c, v);
        let fake = FakeTape::with_files(vec![pad(vec![1u8; 10]), pad(vec![2u8; 10])], BS);
        fake.state().unreadable = vec![0];
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), false),
            &[Some(SERIAL)],
        )
        .expect_err("a serial-less row with a live volume refuses");
        let msg = err.to_string();
        assert!(msg.contains("cartridge erase refused"), "{msg}");
        assert!(msg.contains("\"L6-0003\""), "{msg}");
        assert!(
            msg.contains(&format!("tapectl cartridge edit L6-0003 --serial {SERIAL}")),
            "{msg}"
        );
        assert!(msg.contains("Nothing was written"), "{msg}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
        assert_eq!(status_of(&conn, "volumes", v), "sealed");

        // The control: the volume given up, the same tape is erased.
        conn.execute(
            "UPDATE volumes SET status = 'retired' WHERE id = ?1",
            params![v],
        )
        .unwrap();
        run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), true),
            &[Some(SERIAL)],
        )
        .expect("nothing live on a serial-less row: no refusal");
    }

    /// ADR-0012 item 365 (Q2, review 15 G1-2): the blank/EMPTY "owed" check
    /// finds the cartridge by the operator's serial claim too, as the
    /// cross-check does, so a claimed cartridge's live volume is refused
    /// (#536) rather than "nothing to erase".
    #[test]
    fn a_claimed_cartridge_that_reads_blank_with_a_live_volume_is_refused() {
        for (what, fake) in nothing_on_it() {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge_without_serial(&conn, "L6-0009", "in_use");
            conn.execute(
                "UPDATE cartridges SET operator_serial = ?1 WHERE id = ?2",
                params![SERIAL, c],
            )
            .unwrap();
            let v = add_volume(&conn, "L6-0009", UUID, "sealed");
            mount(&conn, c, v);
            let msg = run(
                &conn,
                &fake,
                opts(EraseMode::Short, None, false),
                &[Some(SERIAL)],
            )
            .expect_err("a live volume on the claimed cartridge is refused")
            .to_string();
            assert!(msg.contains("volume \"L6-0009\""), "{what}: {msg}");
            assert!(msg.contains("mark-erased L6-0009 --force"), "{what}: {msg}");
            assert!(writes(&fake).is_empty(), "{what}");
        }
    }

    /// Issue #434: the same unreadable File 0, on a chip that reads zero MiB
    /// ever written, is a cartridge nobody has written -- reported as that,
    /// not as another block size or a medium error, and still `Unreadable`
    /// (the JSON kind is unchanged). A chip that reads anything else, or
    /// nothing, keeps the old words.
    #[test]
    fn an_unreadable_tape_on_a_chip_reading_zero_written_is_reported_never_written() {
        for (life, never_written) in [(Some(0), true), (Some(5), false), (None, false)] {
            let conn = crate::db::open_memory().unwrap();
            let fake = FakeTape::with_files(vec![pad(vec![1u8; 10]), pad(vec![2u8; 10])], BS);
            fake.state().unreadable = vec![0];
            let report = run_with(
                &conn,
                &fake,
                opts(EraseMode::Short, None, true),
                &[Some(SERIAL)],
                life,
            )
            .expect("dry run");
            assert_eq!(report.medium, MediumKind::Unreadable);
            let detail = report.detail.as_deref().unwrap();
            assert_eq!(
                detail.contains("never written (chip: 0 MiB written in its life)"),
                never_written,
                "{life:?}: {detail}"
            );
            assert_eq!(
                detail.contains("not provably blank"),
                !never_written,
                "{life:?}: {detail}"
            );
        }
    }

    /// A blank tape: reported blank, nothing written, nothing recorded, and
    /// a success.
    #[test]
    fn a_blank_tape_is_a_no_op_success() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(Vec::new(), BS);
        for mode in [EraseMode::Short, EraseMode::Long] {
            let report = run(&conn, &fake, opts(mode, None, false), &[Some(SERIAL)])
                .expect("nothing to erase is a success");
            assert_eq!(report.medium, MediumKind::Blank);
            assert_eq!(report.outcome, EraseOutcome::NothingToErase);
        }
        assert!(writes(&fake).is_empty());
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0);
    }

    /// An EMPTY File 0 is what the short erase leaves: a no-op under it, and
    /// erased whole under `--long`, reading back blank.
    #[test]
    fn an_empty_file_zero_is_a_no_op_short_and_erased_long() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(vec![Vec::new()], BS);
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .expect("no-op");
        assert_eq!(report.outcome, EraseOutcome::NothingToErase);
        assert!(writes(&fake).is_empty());

        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Long, Some(SERIAL), false),
            &[Some(SERIAL)],
        )
        .expect("long erase");
        assert_eq!(report.outcome, EraseOutcome::Erased);
        assert_eq!(report.medium_after, Some(MediumKind::Blank));
        assert!(fake.state().files.is_empty());
        assert!(writes(&fake).contains(&Op::Erase(0)));
    }

    /// A drive that says done and erases nothing: the read-back finds the
    /// volume still there — exit 6, nothing recorded.
    #[test]
    fn a_drive_that_does_not_erase_fails_the_verify_and_records_nothing() {
        for mode in [EraseMode::Short, EraseMode::Long] {
            let conn = crate::db::open_memory().unwrap();
            let fake = sealed_tape("L6-0001");
            fake.state().writes_vanish = true;
            let err = run(
                &conn,
                &fake,
                opts(mode, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .unwrap_err();
            assert!(err.to_string().contains("says otherwise"), "{err}");
            assert_eq!(exit_code(err), 6, "{mode:?}");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0);
            assert_eq!(contact(&conn).1.as_deref(), Some("failed"));
        }
    }

    /// The chip reports a different serial after the erase: the cartridge in
    /// the drive is not the one identified — exit 6, nothing recorded.
    #[test]
    fn a_chip_serial_that_changes_fails_the_verify() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            // Before, at the erase, and after it: the third read differs.
            &[Some(SERIAL), Some(SERIAL), Some("SOMEONEELSE")],
        )
        .unwrap_err();
        assert!(err.to_string().contains("SOMEONEELSE"), "{err}");
        assert_eq!(exit_code(err), 6);
        assert_eq!(writes(&fake), vec![Op::Write(0)], "the erase did run");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
    }

    /// The chip unreadable after the erase: no verdict — exit 3, nothing
    /// recorded.
    #[test]
    fn a_chip_unreadable_after_the_erase_is_inconclusive() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL), Some(SERIAL), None],
        )
        .unwrap_err();
        assert_eq!(exit_code(err), 3);
        assert_eq!(writes(&fake), vec![Op::Write(0)], "the erase did run");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
    }

    /// A write-protected cartridge is identified (read-only), then refused
    /// at the read-write open, as st refuses it: exit 2, untouched.
    #[test]
    fn a_write_protected_cartridge_is_refused_at_the_erase_untouched() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        fake.write_protect();
        let before = fake.state().files.clone();
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("Read-only file system"), "{err}");
        assert_eq!(exit_code(err), 2);
        assert_eq!(fake.state().files, before);
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly, OpenMode::ReadWrite]);
    }

    /// An erase that fails part-way (a long erase st fails with EIO): exit
    /// 4, nothing recorded.
    #[test]
    fn an_erase_that_fails_part_way_exits_4() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        fake.state().erase_fails = true;
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Long, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("part-way"), "{err}");
        assert_eq!(exit_code(err), 4);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
    }

    /// ADR-0012 item 339 (RV-3), through the erase itself: `volume retire`
    /// gives up L6-0001, then this command's erase of its cartridge either
    /// fails part-way (it reached the tape, and nothing was recorded) or
    /// refuses at the typed label (it wrote nothing). `volume unretire`
    /// refuses the first, which may have left the tape partly blank, and
    /// returns the second. What tells them apart is what the erase itself
    /// leaves in the catalog, so it is read here from the real command.
    #[test]
    fn volume_unretire_refuses_after_an_erase_that_reached_the_tape_and_was_not_recorded() {
        use crate::cli::volume::{volume_retire, volume_unretire};
        for (fails_part_way, confirm) in [(true, "L6-0001"), (false, "L6-0002")] {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge(&conn, "L6-0001", SERIAL, "in_use");
            let v = add_volume(&conn, "L6-0001", UUID, "sealed");
            mount(&conn, c, v);
            volume_retire(
                &conn,
                &Config::default(),
                "L6-0001",
                crate::cli::Globals {
                    yes: true,
                    ..crate::cli::Globals::default()
                },
            )
            .unwrap();
            assert_eq!(status_of(&conn, "cartridges", c), "pending_erase");

            let fake = sealed_tape("L6-0001");
            fake.state().erase_fails = fails_part_way;
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Long, Some(confirm), false),
                &[Some(SERIAL)],
            )
            .unwrap_err();
            assert_eq!(
                contact(&conn),
                ("cartridge erase".into(), Some("failed".into()), Some(c))
            );
            let unretired = volume_unretire(&conn, "L6-0001", crate::cli::Globals::default());
            if fails_part_way {
                assert!(err.to_string().contains("part-way"), "{err}");
                let refusal = unretired.expect_err("the tape may be partly erased");
                assert!(
                    refusal
                        .to_string()
                        .contains("began after the retirement and was not recorded"),
                    "{refusal}"
                );
                assert_eq!(status_of(&conn, "volumes", v), "retired");
                assert_eq!(status_of(&conn, "cartridges", c), "pending_erase");
            } else {
                assert!(err.to_string().contains("does not match"), "{err}");
                assert!(writes(&fake).is_empty(), "nothing was written");
                unretired.expect("an erase that wrote nothing does not block");
                assert_eq!(status_of(&conn, "volumes", v), "sealed");
                assert_eq!(status_of(&conn, "cartridges", c), "in_use");
            }
        }
    }

    /// ADR-0012 item 341 (RX-5, RV3-1): a volume bound by barcode has a
    /// cartridge row with no serial, so the chip's serial names no cartridge
    /// and the erase's contact opens with none. An erase of it that fails
    /// part-way still refuses both unretires: the contact names the volume
    /// File 0's uuid resolved, and the guard finds the erase by it.
    #[test]
    fn both_unretires_refuse_after_a_part_way_erase_of_a_cartridge_with_no_serial() {
        use crate::cli::cartridge::{cartridge_retire, cartridge_unretire};
        use crate::cli::volume::{volume_retire, volume_unretire};
        for by_cartridge in [false, true] {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge_without_serial(&conn, "BC0001", "in_use");
            let v = add_volume(&conn, "L6-0001", UUID, "sealed");
            mount(&conn, c, v);
            if by_cartridge {
                cartridge_retire(
                    &conn,
                    &Config::default(),
                    "BC0001",
                    None,
                    true,
                    crate::cli::Globals {
                        yes: true,
                        ..crate::cli::Globals::default()
                    },
                )
                .unwrap();
            } else {
                volume_retire(
                    &conn,
                    &Config::default(),
                    "L6-0001",
                    crate::cli::Globals {
                        yes: true,
                        ..crate::cli::Globals::default()
                    },
                )
                .unwrap();
            }

            let fake = sealed_tape("L6-0001");
            fake.state().erase_fails = true;
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Long, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .unwrap_err();
            assert!(err.to_string().contains("part-way"), "{err}");
            assert!(!writes(&fake).is_empty(), "the erase reached the tape");

            let unretired = if by_cartridge {
                cartridge_unretire(&conn, "BC0001", crate::cli::Globals::default())
            } else {
                volume_unretire(&conn, "L6-0001", crate::cli::Globals::default())
            };
            let refusal = unretired.expect_err("the tape may be partly erased");
            assert!(
                refusal
                    .to_string()
                    .contains("began after the retirement and was not recorded"),
                "by_cartridge={by_cartridge}: {refusal}"
            );
            assert_eq!(status_of(&conn, "volumes", v), "retired");
        }
    }

    /// ADR-0012 item 341 (RX-5): the guard above rests on the erase's
    /// contact row, its volume and its recheck journal row. When any of them
    /// cannot be written, the erase refuses before the tape is touched (exit
    /// 2, nothing written), rather than erase on a record that is not there.
    #[test]
    fn an_erase_whose_contact_or_recheck_row_is_not_recorded_writes_nothing() {
        for (what, trigger) in [
            (
                "contact",
                "CREATE TEMP TRIGGER no_contact BEFORE INSERT ON cartridge_contacts
                 BEGIN SELECT RAISE(ABORT, 'injected: contact insert fails'); END;",
            ),
            (
                "contact's volume",
                "CREATE TEMP TRIGGER no_stamp BEFORE UPDATE OF volume_id ON cartridge_contacts
                 BEGIN SELECT RAISE(ABORT, 'injected: contact update fails'); END;",
            ),
            (
                "recheck journal",
                "CREATE TEMP TRIGGER no_recheck BEFORE INSERT ON mam_journal
                 WHEN NEW.hook = 'cartridge_erase_recheck'
                 BEGIN SELECT RAISE(ABORT, 'injected: journal insert fails'); END;",
            ),
        ] {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge_without_serial(&conn, "BC0001", "pending_erase");
            let v = add_volume(&conn, "L6-0001", UUID, "retired");
            mount(&conn, c, v);
            conn.execute_batch(trigger).unwrap();
            let fake = sealed_tape("L6-0001");
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Long, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .expect_err(what);
            assert!(
                err.to_string().contains("Nothing was written"),
                "{what}: {err}"
            );
            assert_eq!(exit_code(err), 2, "{what}: the tape untouched");
            assert!(writes(&fake).is_empty(), "{what}: nothing was written");
            assert_eq!(status_of(&conn, "volumes", v), "retired");
        }
    }

    /// ADR-0012 item 339 (DELTA-2): the cross-check reads each volume's
    /// given-up status, then takes its lock. A `volume unretire` (or
    /// `cartridge unretire`) that commits between the two returns the volume
    /// to service; the erase reads it again under the lock and refuses, as
    /// its first reading would have, before anything is written.
    #[test]
    fn a_volume_returned_to_service_before_the_locks_is_refused_untouched() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_file = tmp.path().join("tapectl.db");
        let conn = crate::db::open(&db_file).unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        BEFORE_THE_LOCKS.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let other = crate::db::open(&db_file).unwrap();
                let back = "UPDATE volumes SET status = 'sealed' WHERE label = 'L6-0001';
                            UPDATE cartridges SET status = 'in_use' WHERE barcode = 'L6-0001';";
                other.execute_batch(back).unwrap();
            }));
        });
        let fake = sealed_tape("L6-0001");
        let before = fake.state().files.clone();
        let run = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        );
        BEFORE_THE_LOCKS.with(|hook| hook.borrow_mut().take());
        let err = run.expect_err("the volume is in service again");
        let text = err.to_string();
        assert!(
            text.contains("holds volume \"L6-0001\"")
                && text.contains("which the catalog holds as sealed")
                && text.contains("Nothing was written"),
            "{text}"
        );
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty(), "nothing was written");
        assert_eq!(fake.state().files, before);
        assert_eq!(status_of(&conn, "volumes", v), "sealed");
        assert_eq!(status_of(&conn, "cartridges", c), "in_use");
    }

    /// #388: the short erase's filemark refused with Logical Block
    /// Protection armed (`TapectlError::LbpRefusal`, ADR-0012 item 174) is
    /// reported as any failed erase is — exit 4, part-way, nothing recorded
    /// — with the refusal's own words kept. Outside a write session nothing
    /// retries it.
    #[test]
    fn an_lbp_refusal_of_the_erase_is_an_erase_that_failed_part_way() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        {
            let mut s = fake.state();
            s.protection = crate::store::Protection::Lbp { reads: true };
            s.lbp_refusals
                .push(crate::store::LbpRefusalAt::deferred(0, 0, 0));
        }
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(matches!(err, TapectlError::EraseIncomplete(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("part-way"), "{msg}");
        assert!(
            msg.contains("refused with Logical Block Protection armed"),
            "the refusal named: {msg}"
        );
        assert_eq!(exit_code(err), 4);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
    }

    /// No File 0 label and no chip serial: refused, untouched.
    #[test]
    fn no_label_and_no_serial_refuses() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(vec![pad(b"foreign".to_vec())], BS);
        let err = run(&conn, &fake, opts(EraseMode::Short, None, false), &[None]).unwrap_err();
        assert!(err.to_string().contains("chip serial"), "{err}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
    }

    /// The chip unreadable BEFORE the erase (sg permissions, no sg3-utils, a
    /// wrong device_sg), on a tape whose File 0 label would otherwise give
    /// consent: nothing could prove afterwards that the cartridge erased is
    /// the one identified, nor record it by serial (item 51). Refused before
    /// consent, exit 2, the drive never opened read-write. A dry run still
    /// identifies the tape, but offers no word to confirm with and says why.
    #[test]
    fn a_chip_unreadable_before_the_erase_refuses_untouched() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let before = fake.state().files.clone();
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[None],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("chip serial"), "{msg}");
        assert!(msg.contains("tapectl volume identify"), "{msg}");
        assert!(msg.contains("Nothing was written"), "{msg}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
        assert_eq!(fake.state().files, before);
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0);

        let report = run(&conn, &fake, opts(EraseMode::Short, None, true), &[None])
            .expect("a dry run still identifies");
        assert_eq!(report.outcome, EraseOutcome::WouldErase);
        assert_eq!(report.confirm_label, None, "no word will be accepted");
        assert!(
            report.notes.iter().any(|n| n.contains("chip serial")),
            "{:?}",
            report.notes
        );
        assert!(writes(&fake).is_empty());
    }

    /// A cartridge swapped while consent was being asked, from one tape
    /// whose File 0 cannot be read to another (any two of those read the
    /// same, so the File 0 recheck cannot tell them apart): the chip, read
    /// again with the drive open read-write, names another cartridge.
    /// Refused before the erase — exit 2, nothing written — and the read is
    /// journalled against the contact.
    #[test]
    fn a_cartridge_swapped_before_the_erase_is_refused_untouched() {
        let conn = crate::db::open_memory().unwrap();
        let fake = FakeTape::with_files(vec![pad(vec![1u8; 10]), pad(vec![2u8; 10])], BS);
        fake.state().unreadable = vec![0];
        let before = fake.state().files.clone();
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), false),
            &[Some(SERIAL), Some("OTHERTAPE")],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("OTHERTAPE"), "{msg}");
        assert!(msg.contains("Nothing was written"), "{msg}");
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty(), "{:?}", fake.ops());
        assert_eq!(fake.state().files, before);
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly, OpenMode::ReadWrite]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM mam_journal
                 WHERE hook = 'cartridge_erase_recheck' AND contact_id IS NOT NULL"
            ),
            1
        );

        // ... and a chip that cannot be read at that point refuses too.
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), false),
            &[Some(SERIAL), None],
        )
        .unwrap_err();
        assert_eq!(exit_code(err), 2);
        assert!(writes(&fake).is_empty());
    }

    /// The tape is written, then the read-only reopen for the read-back
    /// fails (a drive or transport error): exit 3, saying the tape WAS
    /// erased — never 2, whose meaning is "the tape untouched".
    #[test]
    fn a_verify_reopen_that_fails_after_the_erase_is_inconclusive() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        fake.state().fail_opens = vec![3];
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("was erased"), "{msg}");
        assert!(msg.contains("nothing was recorded"), "{msg}");
        assert_eq!(exit_code(err), 3);
        assert_eq!(writes(&fake), vec![Op::Write(0)], "the erase did run");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM cartridges"), 0);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0);
    }

    /// The registration step's collision is found BEFORE the erase: a row
    /// wearing the chip's serial as its barcode refuses, untouched.
    #[test]
    fn a_barcode_that_is_the_serial_refuses_before_the_erase() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES (?1, 'LTO-6', 2500000000000, 'available')",
            [SERIAL],
        )
        .unwrap();
        let fake = sealed_tape("L6-0001");
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("BARCODE"), "{err}");
        assert!(writes(&fake).is_empty());
    }

    /// ADR-0012 item 216: the facts come once, BEFORE the refusal they
    /// explain, on piped stdin (a test's stdin is never a terminal) — never
    /// folded into the refusal after it. The same for a refusal from the
    /// catalog cross-check, with or without `--dry-run`; and an erase that
    /// goes ahead shows them once, before its consent.
    #[test]
    fn the_facts_come_once_before_the_refusal_on_piped_stdin() {
        let conn = crate::db::open_memory().unwrap();
        let fake = sealed_tape("L6-0001");
        let (r, shown) = run_showing(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
            None,
        );
        let err = r.unwrap_err().to_string();
        assert!(err.contains("non-interactive session"), "{err}");
        assert_eq!(shown.len(), 1, "once: {shown:?}");
        assert!(
            shown[0].iter().any(|l| l.contains("File 0 label: L6-0001")),
            "{shown:?}"
        );
        assert!(
            !err.contains("chip serial:") && !err.contains("File 0 label:"),
            "the facts precede the refusal, not follow it inside: {err}"
        );

        // A refusal from the cross-check: the catalog's own line is there.
        let conn = crate::db::open_memory().unwrap();
        add_volume(&conn, "L6-0001", UUID, "sealed");
        for dry_run in [true, false] {
            let (r, shown) = run_showing(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), dry_run),
                &[Some(SERIAL)],
                None,
            );
            let err = r.unwrap_err().to_string();
            assert!(err.contains("tapectl volume retire L6-0001"), "{err}");
            assert_eq!(shown.len(), 1, "dry run {dry_run}: {shown:?}");
            assert!(
                shown[0]
                    .iter()
                    .any(|l| l.contains("catalog:      volume L6-0001 — sealed")),
                "dry run {dry_run}: {shown:?}"
            );
        }

        // Going ahead: once, before the consent. A dry run that passes shows
        // nothing here: its report is what the command prints.
        let conn = crate::db::open_memory().unwrap();
        let (r, shown) = run_showing(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
            None,
        );
        assert_eq!(r.unwrap().outcome, EraseOutcome::WouldErase);
        assert!(shown.is_empty(), "{shown:?}");
        let (r, shown) = run_showing(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
            None,
        );
        assert_eq!(r.unwrap().outcome, EraseOutcome::Erased);
        assert_eq!(shown.len(), 1, "{shown:?}");
    }

    /// ADR-0012 items 216 and 316: the consent names whose volume the tape
    /// holds, as the facts say — one the catalog does not hold (a uuid this
    /// catalog does not know), this catalog's own (given up, with its
    /// status), or no volume at all.
    #[test]
    fn the_consent_names_whose_volume_the_tape_holds() {
        let consent = |conn: &Connection, fake: &FakeTape| {
            run(
                conn,
                fake,
                opts(EraseMode::Short, None, false),
                &[Some(SERIAL)],
            )
            .unwrap_err()
            .to_string()
        };

        let conn = crate::db::open_memory().unwrap();
        let err = consent(&conn, &sealed_tape("UPG-1"));
        assert!(
            err.starts_with(&format!(
                "short ERASE the tape in {DEVICE} (UPG-1, the catalog does not hold this volume) \
                 refused"
            )),
            "{err}"
        );

        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let err = consent(&conn, &sealed_tape("L6-0001"));
        assert!(
            err.contains("(L6-0001, this catalog's retired volume)"),
            "{err}"
        );

        let conn = crate::db::open_memory().unwrap();
        let foreign = FakeTape::with_files(vec![pad(b"tar archive, not ours".to_vec())], BS);
        let err = consent(&conn, &foreign);
        assert!(err.contains("(not written by tapectl)"), "{err}");
        assert!(err.contains(&format!("--confirm-label {SERIAL}")), "{err}");
    }

    // ── #536: a tape that reads blank or EMPTY, and a catalog that still
    //    has a volume on that cartridge ──

    /// The blank tape and the EMPTY File 0 (under the short erase) the
    /// cross-check used to be skipped for.
    fn nothing_on_it() -> [(&'static str, FakeTape); 2] {
        [
            ("blank", FakeTape::with_files(Vec::new(), BS)),
            ("EMPTY", FakeTape::with_files(vec![Vec::new()], BS)),
        ]
    }

    /// #536: a live sealed volume the catalog binds (by the chip serial) to
    /// a cartridge whose tape reads blank or EMPTY is no longer "nothing to
    /// erase", exit 0: the command refuses, the tape untouched, names the
    /// volume, and names `cartridge mark-erased <barcode>` with the flag it
    /// needs from the cartridge's status. A dry run refuses the same way.
    #[test]
    fn a_live_volume_on_a_cartridge_that_reads_blank_or_empty_is_refused_naming_mark_erased() {
        for (what, fake) in nothing_on_it() {
            for dry_run in [false, true] {
                let conn = crate::db::open_memory().unwrap();
                let c = add_cartridge(&conn, "L6-0009", SERIAL, "in_use");
                let v = add_volume(&conn, "L6-0009", UUID, "sealed");
                mount(&conn, c, v);
                let (r, shown) = run_showing(
                    &conn,
                    &fake,
                    opts(EraseMode::Short, None, dry_run),
                    &[Some(SERIAL)],
                    None,
                );
                let err = r.expect_err("a live volume on the cartridge is refused");
                let msg = err.to_string();
                assert!(msg.contains("volume \"L6-0009\""), "{what}: {msg}");
                assert!(
                    msg.contains("`tapectl cartridge mark-erased L6-0009 --force`"),
                    "{what}: {msg}"
                );
                assert!(msg.contains("Nothing was written"), "{what}: {msg}");
                assert_eq!(exit_code(err), 2, "{what}");
                assert!(writes(&fake).is_empty(), "{what}");
                assert_eq!(status_of(&conn, "volumes", v), "sealed", "{what}");
                assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0, "{what}");
                assert_eq!(shown.len(), 1, "{what}: the facts, once: {shown:?}");
                assert!(
                    shown[0]
                        .iter()
                        .any(|l| l.contains("volume L6-0009 — sealed")),
                    "{what}: {shown:?}"
                );
            }
        }
    }

    /// From `pending_erase` the remedy needs no flag: `mark-erased` asks no
    /// consent there.
    #[test]
    fn the_remedy_names_no_flag_from_pending_erase() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0009", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0009", UUID, "sealed");
        mount(&conn, c, v);
        let fake = FakeTape::with_files(Vec::new(), BS);
        let msg = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .unwrap_err()
        .to_string();
        assert!(
            msg.contains("`tapectl cartridge mark-erased L6-0009`"),
            "{msg}"
        );
        assert!(!msg.contains("--force"), "{msg}");
    }

    /// The remedy, tried in the state that printed it: `cartridge
    /// mark-erased L6-0009` refuses unattended without `--force`, and with
    /// it records the volume erased; `cartridge erase` then has nothing to
    /// erase and nothing owed, and succeeds.
    #[test]
    fn the_named_mark_erased_works_and_the_erase_then_succeeds() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0009", SERIAL, "in_use");
        let v = add_volume(&conn, "L6-0009", UUID, "sealed");
        mount(&conn, c, v);
        let fake = FakeTape::with_files(Vec::new(), BS);
        let msg = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("mark-erased L6-0009 --force"), "{msg}");

        let unforced = crate::cli::cartridge::cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "L6-0009",
            false,
            crate::cli::Globals::default(),
        );
        assert!(unforced.is_err(), "the flag is needed from in_use");
        crate::cli::cartridge::cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "L6-0009",
            true,
            crate::cli::Globals::default(),
        )
        .expect("the remedy as printed");
        assert_eq!(status_of(&conn, "volumes", v), "erased");

        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .expect("nothing owed now");
        assert_eq!(report.outcome, EraseOutcome::NothingToErase);
        assert!(writes(&fake).is_empty());
    }

    /// #536, the issue's own state: the live volume on the blank tape holds
    /// the only copy of a version. The refusal still names `mark-erased`;
    /// run as printed it stops at the Tier-3 floor (no flag reaches it),
    /// whose refusal names a way to make another copy that does not read
    /// this tape: the version staged again from its source, then written.
    #[test]
    fn a_live_sole_copy_on_a_blank_tape_is_refused_and_the_floor_names_a_way_on() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0009", SERIAL, "in_use");
        let v = add_volume(&conn, "L6-0009", UUID, "sealed");
        mount(&conn, c, v);
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 'media', 0, 'active');
             INSERT INTO units (id, uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES (1, 'u1', 'photos', 1, 'mtime_size', 1, 'active');
             INSERT INTO snapshots (id, unit_id, version, snapshot_type, status, source_path)
                 VALUES (1, 1, 1, 'full', 'current', '/srv/photos');
             INSERT INTO stage_sets (id, snapshot_id, status, slice_size)
                 VALUES (1, 1, 'cleaned', 524288);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (1, 1, ?1, 'completed')",
            params![v],
        )
        .unwrap();
        let fake = FakeTape::with_files(Vec::new(), BS);
        let msg = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("it counts as a live copy"), "{msg}");
        assert!(msg.contains("mark-erased L6-0009 --force"), "{msg}");

        let floor = crate::cli::cartridge::cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "L6-0009",
            true,
            crate::cli::Globals::default(),
        )
        .expect_err("the floor refuses the only copy")
        .to_string();
        assert!(floor.contains("no --force for this"), "{floor}");
        assert!(
            floor.contains("tapectl stage create photos --version 1"),
            "a way on that does not read this tape: {floor}"
        );
        assert_eq!(status_of(&conn, "volumes", v), "sealed");
    }

    /// U7 (ADR-0012 item 347, Q14): the mismatch refusal names the word it
    /// compared as what it is. The word of a foreign tape, or of one with
    /// nothing on it, is its chip serial, not "the label read from the tape".
    /// Positive control: the operator's wrong label against a tape's label
    /// keeps its wording.
    #[test]
    fn the_mismatch_refusal_names_the_word_it_compared() {
        let conn = crate::db::open_memory().unwrap();
        let foreign = FakeTape::with_files(vec![pad(b"tar archive, not ours".to_vec())], BS);
        let err = run(
            &conn,
            &foreign,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not match"), "{err}");
        assert!(!err.contains("the label read from the tape"), "{err}");
        assert!(err.contains("chip serial"), "{err}");

        for (what, fake) in nothing_on_it() {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
            let v = add_volume(&conn, "L6-0001", UUID, "retired");
            mount(&conn, c, v);
            let o = opts(EraseMode::Short, Some("L6-0001"), false);
            let err = run(&conn, &fake, o, &[Some(SERIAL)])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("--confirm-label \"L6-0001\" does not match")
                    && err.contains("chip serial")
                    && err.contains(SERIAL),
                "{what}: {err}"
            );
            assert!(writes(&fake).is_empty(), "{what}");
        }

        let conn = crate::db::open_memory().unwrap();
        let err = run(
            &conn,
            &sealed_tape("L6-0001"),
            opts(EraseMode::Short, Some("L6-0002"), false),
            &[Some(SERIAL)],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "--confirm-label \"L6-0002\" does not match \"L6-0001\", the label read from \
                 the tape in the drive"
            ),
            "{err}"
        );
    }

    /// #536 and #537: a volume the catalog has GIVEN UP (retired) on a
    /// cartridge whose tape reads blank or EMPTY — an erase by hand, or one
    /// whose record did not finish — is owed its record. The short erase
    /// runs again (seconds), is read back and is recorded, so the record is
    /// true and `volume init` takes its proof (item 57). The word is the
    /// chip serial: the tape carries no label.
    #[test]
    fn a_retired_volume_on_a_cartridge_that_reads_blank_or_empty_is_erased_again_and_recorded() {
        for (what, fake) in nothing_on_it() {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
            let v = add_volume(&conn, "L6-0001", UUID, "retired");
            mount(&conn, c, v);

            let probe = run(
                &conn,
                &fake,
                opts(EraseMode::Short, None, true),
                &[Some(SERIAL)],
            )
            .expect("a dry run");
            assert_eq!(probe.outcome, EraseOutcome::WouldErase, "{what}");
            assert_eq!(probe.confirm_label.as_deref(), Some(SERIAL), "{what}");
            assert!(
                probe
                    .lines()
                    .iter()
                    .any(|l| l.contains("volume L6-0001 — retired")),
                "{what}: {:?}",
                probe.lines()
            );

            // The volume's label is not the word: the tape does not carry it.
            let refused = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            );
            assert!(refused.is_err(), "{what}");
            assert!(writes(&fake).is_empty(), "{what}");

            let report = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some(SERIAL), false),
                &[Some(SERIAL)],
            )
            .expect("erased again and recorded");
            assert_eq!(report.outcome, EraseOutcome::Erased, "{what}");
            assert_eq!(report.medium_after, Some(MediumKind::Empty), "{what}");
            let r = report.recorded.expect("recorded");
            assert_eq!(r.volumes_erased, vec!["L6-0001".to_string()], "{what}");
            assert_eq!(status_of(&conn, "volumes", v), "erased", "{what}");
            assert_eq!(status_of(&conn, "cartridges", c), "available", "{what}");
            assert_eq!(contact(&conn).2, Some(c), "{what}");
        }
    }

    /// The control: a blank or EMPTY tape on a cartridge the catalog knows
    /// with nothing left on it (its volume already erased) is still nothing
    /// to erase, and a success.
    #[test]
    fn a_known_cartridge_with_nothing_owed_is_still_nothing_to_erase() {
        for (what, fake) in nothing_on_it() {
            let conn = crate::db::open_memory().unwrap();
            let c = add_cartridge(&conn, "L6-0001", SERIAL, "available");
            let v = add_volume(&conn, "L6-0001", UUID, "erased");
            mount(&conn, c, v);
            conn.execute(
                "UPDATE cartridge_volumes SET unmounted_at = datetime('now')",
                [],
            )
            .unwrap();
            let report = run(
                &conn,
                &fake,
                opts(EraseMode::Short, None, false),
                &[Some(SERIAL)],
            )
            .expect("nothing to erase");
            assert_eq!(report.outcome, EraseOutcome::NothingToErase, "{what}");
            assert!(writes(&fake).is_empty(), "{what}");
            assert_eq!(count(&conn, "SELECT COUNT(*) FROM events"), 0, "{what}");
        }
    }

    // ---- DI-8 (#613; `volume-format-v3.md` §1.2 rules 2 and 6): a Layout 3
    // tape whose File 0 is damaged is named by its seal.

    /// [`sealed_tape`] with File 0 damaged: it reads, and does not parse.
    fn damaged_file0_tape(label: &str) -> FakeTape {
        let fake = sealed_tape(label);
        fake.state().files[0] = pad(b"[volume]\n!! damaged !!\n".to_vec());
        fake
    }

    /// DI-8 (#613; `volume-format-v3.md` §1.2 rules 2 and 6): a Layout 3
    /// tape whose File 0 reads but does not parse is not "not written by
    /// tapectl". The seal is probed at the position File 3 plans for it; a
    /// seal that reads names the volume, and the tape is a tapectl volume
    /// whose consent word is that label, not the chip serial.
    #[test]
    fn a_tape_whose_file0_is_damaged_is_named_by_its_seal() {
        let conn = crate::db::open_memory().unwrap();
        let fake = damaged_file0_tape("L6-0001");
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run succeeds");
        assert_eq!(report.medium, MediumKind::Tapectl);
        assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
        let sealed = report.sealed.as_ref().expect("the seal was read");
        assert_eq!(sealed.volume, "L6-0001");
        assert_eq!(sealed.position, 5);
        let detail = report.detail.as_deref().expect("the damage is said");
        assert!(detail.contains("does not parse"), "{detail}");
        assert!(!detail.contains("not written by tapectl"), "{detail}");
        assert!(
            report.consent_action().contains("L6-0001"),
            "{}",
            report.consent_action()
        );
        assert!(writes(&fake).is_empty());
    }

    /// Item 347 R3 kept out of DI-8: File 3 is only where the seal is looked
    /// for, and the seal, accepted by rule 6, is what names the volume. A
    /// File 3 that parses but is not self-consistent (an entry gone) still
    /// plans the seal, so a damaged File 0 in front of it does not make the
    /// tape "not written by tapectl".
    #[test]
    fn a_damaged_file0_before_an_inconsistent_front_index_is_still_named_by_its_seal() {
        let conn = crate::db::open_memory().unwrap();
        let fake = damaged_file0_tape("L6-0001");
        let cut = crate::volume::tape_map::tests::without_entry(&fake.state().files[3], 4);
        fake.state().files[3] = pad(cut);
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run succeeds");
        assert_eq!(report.medium, MediumKind::Tapectl, "{:?}", report.detail);
        assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
        assert_eq!(report.sealed.as_ref().map(|s| s.position), Some(5));
    }

    /// DI-8: the typed label erases it; the chip serial, the consent of a
    /// tape not written by tapectl, does not.
    #[test]
    fn a_tape_whose_file0_is_damaged_is_erased_with_the_label_its_seal_names() {
        let conn = crate::db::open_memory().unwrap();
        let fake = damaged_file0_tape("L6-0001");
        let before = fake.state().files.clone();
        let err = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some(SERIAL), false),
            &[Some(SERIAL)],
        )
        .unwrap_err();
        assert_eq!(exit_code(err), 2);
        assert_eq!(fake.state().files, before);
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
        )
        .expect("erased with the label");
        assert_eq!(report.outcome, EraseOutcome::Erased);
    }

    /// DI-8's positive control: a File 0 that is not tapectl's, on a tape
    /// whose File 3 is no front index, stays "not written by tapectl",
    /// confirmed by the chip serial.
    #[test]
    fn a_damaged_file0_with_no_front_index_behind_it_stays_foreign() {
        let conn = crate::db::open_memory().unwrap();
        let fake = damaged_file0_tape("L6-0001");
        fake.state().files[3] = pad(b"not a front index".to_vec());
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run succeeds");
        assert_eq!(report.medium, MediumKind::Foreign);
        assert_eq!(report.confirm_label.as_deref(), Some(SERIAL));
        assert!(report.sealed.is_none());
    }

    /// DI-8's other control: a damaged File 0 names no uuid, so the catalog
    /// finds the volume through the chip serial alone, and a volume it still
    /// holds on this cartridge is refused, naming `volume retire`, with the
    /// label the seal names typed as the consent word. Nothing is written,
    /// and no "also labelled" note is made of a uuid nobody read.
    #[test]
    fn a_damaged_file0_tape_the_catalog_still_holds_by_its_chip_is_refused() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "in_use");
        let v = add_volume(&conn, "L6-0001", UUID, "sealed");
        mount(&conn, c, v);
        let fake = damaged_file0_tape("L6-0001");
        let (r, shown) = run_showing(
            &conn,
            &fake,
            opts(EraseMode::Short, Some("L6-0001"), false),
            &[Some(SERIAL)],
            None,
        );
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("tapectl volume retire L6-0001"), "{msg}");
        assert!(msg.contains("chip serial"), "{msg}");
        assert!(writes(&fake).is_empty());
        let facts = shown.concat().join("\n");
        assert!(!facts.contains("also labelled"), "{facts}");
    }

    /// DI-8 parity (#613): on an intact File 0, a volume the catalog has not
    /// given up is refused by its uuid, with or without `--dry-run`, even
    /// when no cartridge row records the chip's serial. With File 0 damaged
    /// there is no uuid; the label the seal names finds the same volume, and
    /// the same refusal follows: the damaged road is never laxer.
    #[test]
    fn a_volume_the_catalog_holds_is_refused_by_the_label_its_seal_names() {
        for damaged in [false, true] {
            for dry_run in [false, true] {
                let conn = crate::db::open_memory().unwrap();
                add_volume(&conn, "L6-0001", UUID, "sealed");
                let fake = if damaged {
                    damaged_file0_tape("L6-0001")
                } else {
                    sealed_tape("L6-0001")
                };
                let err = run(
                    &conn,
                    &fake,
                    opts(EraseMode::Short, Some("L6-0001"), dry_run),
                    &[Some(SERIAL)],
                )
                .expect_err("a volume the catalog holds is refused");
                let msg = err.to_string();
                assert!(
                    msg.contains("tapectl volume retire L6-0001"),
                    "damaged {damaged}, dry run {dry_run}: {msg}"
                );
                let by = if damaged { "seal label" } else { "uuid" };
                assert!(
                    msg.contains(&format!("matched by {by}")),
                    "damaged {damaged}, dry run {dry_run}: {msg}"
                );
                assert!(writes(&fake).is_empty());
            }
        }
    }

    // ---- `volume-format-v3.md` §7.6 (item 269; #560): a volume of
    // another layout. Recorded bytes (`format::foreign_layouts`), File 0 and
    // a seal at file 5, on the in-memory tape; the label File 0 carries is
    // the consent word and the way to reuse the cartridge.

    /// A tape of another layout: its File 0 and seal text, with stand-in
    /// files between.
    fn another_layout_tape(file0: &str, seal: &str) -> FakeTape {
        FakeTape::with_files(
            vec![
                pad(file0.as_bytes().to_vec()),
                pad(b"guide".to_vec()),
                pad(b"#!/bin/sh".to_vec()),
                pad(b"front index".to_vec()),
                pad(vec![7u8; 1000]),
                pad(seal.as_bytes().to_vec()),
            ],
            BS,
        )
    }

    fn layouts() -> [(i64, String, String); 2] {
        use crate::volume::format::foreign_layouts as f;
        [
            (
                2,
                f::LAYOUT_2_FILE_0.to_string(),
                f::LAYOUT_2_SEAL.to_string(),
            ),
            (4, f::layout_4_file_0(), f::layout_4_seal()),
        ]
    }

    /// The facts name it: a volume of Layout N, its label, how to
    /// read it. Its seal is not read, and nothing says it is unsealed.
    #[test]
    fn a_tape_of_another_layout_is_named_by_its_label_and_its_seal_is_not_read() {
        for (n, file0, seal) in layouts() {
            let conn = crate::db::open_memory().unwrap();
            let fake = another_layout_tape(&file0, &seal);
            let report = run(
                &conn,
                &fake,
                opts(EraseMode::Short, None, true),
                &[Some(SERIAL)],
            )
            .expect("a dry run succeeds");
            assert_eq!(report.medium, MediumKind::Tapectl, "layout {n}");
            let f = report.file0.as_ref().expect("File 0 reported");
            assert_eq!(f.label.as_deref(), Some("L6-0001"));
            assert_eq!(f.layout_version, Some(n));
            assert_eq!(report.confirm_label.as_deref(), Some("L6-0001"));
            assert!(report.sealed.is_none(), "layout {n}: no seal was parsed");
            let detail = report.detail.as_deref().expect("said");
            assert!(
                detail.contains(&format!("volume of Layout {n}"))
                    && detail.contains("label \"L6-0001\"")
                    && detail.contains("the tapectl that wrote it")
                    && detail.contains("RESTORE.sh in its own file 2"),
                "{detail}"
            );
            let lines = report.lines().join("\n");
            assert!(!lines.contains("no seal marker found"), "{lines}");
            assert!(writes(&fake).is_empty());
        }
    }

    /// With the typed label the erase works on such a tape, verified and
    /// recorded as for any tapectl tape.
    #[test]
    fn a_tape_of_another_layout_is_erased_with_the_typed_label() {
        for (n, file0, seal) in layouts() {
            let conn = crate::db::open_memory().unwrap();
            let fake = another_layout_tape(&file0, &seal);
            let report = run(
                &conn,
                &fake,
                opts(EraseMode::Short, Some("L6-0001"), false),
                &[Some(SERIAL)],
            )
            .unwrap_or_else(|e| panic!("layout {n}: {e}"));
            assert_eq!(report.outcome, EraseOutcome::Erased, "layout {n}");
            assert_eq!(report.medium_after, Some(MediumKind::Empty));
            assert_eq!(fake.state().files, vec![Vec::<u8>::new()]);
            assert_eq!(
                count(&conn, "SELECT COUNT(*) FROM events WHERE action = 'erased'"),
                1
            );
        }
    }

    /// Without the typed label, or with another, it is refused and the tape
    /// is untouched: no seal is read to say it is safe.
    #[test]
    fn a_tape_of_another_layout_is_not_erased_without_the_typed_label() {
        for (n, file0, seal) in layouts() {
            for confirm in [None, Some("L6-0002")] {
                let conn = crate::db::open_memory().unwrap();
                let fake = another_layout_tape(&file0, &seal);
                let before = fake.state().files.clone();
                let err = run(
                    &conn,
                    &fake,
                    opts(EraseMode::Short, confirm, false),
                    &[Some(SERIAL)],
                )
                .unwrap_err();
                assert_eq!(exit_code(err), 2, "layout {n}, {confirm:?}");
                assert_eq!(fake.state().files, before);
                assert!(writes(&fake).is_empty());
            }
        }
    }

    // ---- Item 316 (DP-2, DP-3; #613): what the erase would cost, and a
    // sealed tape the catalog does not hold.

    /// One version `version` of unit `unit` (made on first use), written
    /// whole to each of `volumes`.
    fn add_version_on(conn: &Connection, unit: &str, version: i64, volumes: &[i64]) {
        conn.execute(
            "INSERT OR IGNORE INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?1, (SELECT id FROM tenants WHERE name = 't'), 'mtime_size', 1,
                     'active')",
            params![unit],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES ((SELECT id FROM units WHERE name = ?1), ?2, 'full', 'current', '/src')",
            params![unit, version],
        )
        .unwrap();
        let snap = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'cleaned', 524288)",
            params![snap],
        )
        .unwrap();
        let set = conn.last_insert_rowid();
        for v in volumes {
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![set, snap, v],
            )
            .unwrap();
        }
    }

    /// The facts the erase showed before it asked for the typed label: the
    /// one block, from a run that reached the consent and was refused there
    /// (no label given, stdin not a terminal).
    fn shown_before_the_label(conn: &Connection, fake: &FakeTape) -> Vec<String> {
        let (r, shown) = run_showing(
            conn,
            fake,
            opts(EraseMode::Short, None, false),
            &[Some(SERIAL)],
            None,
        );
        let err = r.unwrap_err().to_string();
        assert!(err.contains("non-interactive session"), "{err}");
        assert_eq!(shown.len(), 1, "{shown:?}");
        shown.into_iter().next().unwrap()
    }

    /// Item 316's first bullet (DP-2): a given-up volume whose other copy
    /// was quarantined AFTER the retirement. The erase names, before the
    /// typed label, each version on the tape with no other copy that counts
    /// now, and so does the dry run's report; the tape is untouched.
    #[test]
    fn the_erase_of_a_given_up_volume_names_each_version_with_no_other_copy_now() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let other = add_volume(&conn, "L6-0002", "other-uuid", "sealed");
        add_version_on(&conn, "photos", 1, &[v, other]);
        add_version_on(&conn, "docs", 3, &[v, other]);
        // After the retirement, the other copy of photos v1 is found bad.
        conn.execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
            params![other],
        )
        .unwrap();
        add_volume(&conn, "L6-0003", "third-uuid", "sealed");
        let third: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'L6-0003'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             SELECT ss.id, ss.snapshot_id, ?1, 'completed' FROM stage_sets ss
              JOIN snapshots s ON s.id = ss.snapshot_id
              JOIN units u ON u.id = s.unit_id WHERE u.name = 'docs'",
            params![third],
        )
        .unwrap();
        let fake = sealed_tape("L6-0001");
        let before = fake.state().files.clone();

        let shown = shown_before_the_label(&conn, &fake);
        let text = shown.join("\n");
        assert!(
            shown
                .iter()
                .any(|l| l.contains("unit \"photos\" v1") && l.contains("no other copy")),
            "{text}"
        );
        assert!(
            !text.contains("unit \"docs\""),
            "docs v3 still has a copy that counts (L6-0003): {text}"
        );
        let report = run(
            &conn,
            &fake,
            opts(EraseMode::Short, None, true),
            &[Some(SERIAL)],
        )
        .expect("a dry run");
        assert!(
            report
                .lines()
                .iter()
                .any(|l| l.contains("unit \"photos\" v1")),
            "{:?}",
            report.lines()
        );
        assert_eq!(fake.state().files, before);
        assert!(writes(&fake).is_empty());
    }

    /// Item 316's first bullet, the control: every version in service on
    /// the tape has another copy that counts now, and one line says so.
    #[test]
    fn the_erase_says_in_one_line_when_every_version_has_another_copy() {
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let other = add_volume(&conn, "L6-0002", "other-uuid", "sealed");
        add_version_on(&conn, "photos", 1, &[v, other]);
        let shown = shown_before_the_label(&conn, &sealed_tape("L6-0001"));
        let text = shown.join("\n");
        let said: Vec<&String> = shown
            .iter()
            .filter(|l| l.contains("every version in service on this tape has another copy"))
            .collect();
        assert_eq!(said.len(), 1, "{text}");
        assert!(!text.contains("no other copy"), "{text}");
    }

    /// The owner's ruling of 2026-12-23: where the copy that counts is on a
    /// volume an import not settled brought back into service, the erase says
    /// so beside "another copy that counts now". A fact: nothing is refused.
    #[test]
    fn the_erase_says_when_the_other_copy_came_back_with_an_import() {
        use crate::db::marks::{record_import, settle_imports, ImportRecord, ReturnedVolume};
        let conn = crate::db::open_memory().unwrap();
        let c = add_cartridge(&conn, "L6-0001", SERIAL, "pending_erase");
        let v = add_volume(&conn, "L6-0001", UUID, "retired");
        mount(&conn, c, v);
        let other = add_volume(&conn, "L6-0002", "other-uuid", "sealed");
        add_version_on(&conn, "photos", 1, &[v, other]);
        let record = ImportRecord {
            compared: true,
            detail: "kept".into(),
            newest_record: None,
            replaced_newest_record: None,
            returned: vec![ReturnedVolume {
                volume_id: other,
                label: "L6-0002".into(),
                was: "erased".into(),
            }],
        };
        record_import(&conn, "S1", "/b/old.db", &record).unwrap();
        let said = |conn: &Connection| -> usize {
            shown_before_the_label(conn, &sealed_tape("L6-0001"))
                .iter()
                .filter(|l| {
                    l.contains("\"L6-0002\" (erased) out of service")
                        && l.contains("may be the last real one")
                })
                .count()
        };
        assert_eq!(said(&conn), 1);
        settle_imports(&conn).unwrap();
        assert_eq!(said(&conn), 0, "settled");
    }

    /// Item 316's second bullet (DP-3): a sealed tape whose volume the
    /// catalog does not hold is not called "another catalog's volume" (after
    /// a `db import` of an older backup it is this catalog's own newest
    /// tape): the facts and the consent say "the catalog does not hold this
    /// volume", and the facts name `catalog rebuild --from-volume`.
    #[test]
    fn a_sealed_tape_the_catalog_does_not_hold_names_catalog_rebuild() {
        for (what, fake) in [
            ("whole File 0", sealed_tape("UPG-1")),
            ("damaged File 0", damaged_file0_tape("UPG-1")),
        ] {
            let conn = crate::db::open_memory().unwrap();
            let shown = shown_before_the_label(&conn, &fake);
            let text = shown.join("\n");
            assert!(
                text.contains("the catalog does not hold this volume"),
                "{what}: {text}"
            );
            assert!(
                text.contains(&format!(
                    "tapectl catalog rebuild --from-volume --device {DEVICE}"
                )),
                "{what}: {text}"
            );
            assert!(!text.contains("another catalog"), "{what}: {text}");
            let err = run(
                &conn,
                &fake,
                opts(EraseMode::Short, None, false),
                &[Some(SERIAL)],
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.starts_with(&format!(
                    "short ERASE the tape in {DEVICE} (UPG-1, the catalog does not hold this \
                     volume) refused"
                )),
                "{what}: {err}"
            );
        }
    }

    /// `cartridge erase` is a WRITE-family path that also opens the drive
    /// read-only (to identify, and to read its erase back), so it takes no
    /// read path's check (`contact_runner::ReadCheck`): its probe is the
    /// write family's `ensure_medium_loaded`, then its first chip read,
    /// then every store it opens — in that order (issue #355). Moved
    /// unchanged from write.rs's read-path order scan (ADR-0012 item 347,
    /// A1), which the read check made structurally true for the read paths.
    #[test]
    fn erase_probes_for_an_empty_drive_before_its_chip_read_and_every_store() {
        const SRC: &str = include_str!("erase.rs");
        // Every `#[cfg(test)]` module dropped, wherever it stands (issue
        // #654, the shared cut).
        let erase_prod = crate::source_walk::production_text(SRC);
        let at = |needle: &str| {
            erase_prod
                .find(needle)
                .unwrap_or_else(|| panic!("erase.rs no longer has {needle:?}"))
        };
        let probe = at("ensure_medium_loaded(device)?;");
        assert!(
            probe < at("let before = chip();"),
            "probe before the chip read"
        );
        assert!(
            probe < at("TapeStore::open_read(") && probe < at("TapeStore::open("),
            "probe before any store"
        );
    }
}
