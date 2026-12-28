//! The drive as a first-class noun: who produced a reading (issue #295).
//!
//! `sg_logs` pages 0x02/0x03/0x2E are **drive-resident counters** — a
//! property of the machine, read through whichever cartridge happened to be
//! loaded. `health_logs` names only the volume, so the central question in
//! tape diagnostics — *is it the drive or the tape?* — has no column to
//! group by. ADR-0013 §1 answers it with a `drives` table every other record
//! takes a foreign key to, rather than a private drive column per table.
//!
//! This module is the identity half: the parsers that turn what the kernel
//! and sg3-utils already publish into a `serial`/`vendor`/`model`/`firmware`
//! tuple, and the upsert that records it.
//!
//! **Three independent routes to one identity**, in the order
//! [`read_identity`] consults them:
//!
//! 1. `/sys/class/scsi_tape/<node>/device/{vendor,model,rev}` and
//!    `.../vpd_pg80` — a plain file read the kernel already maintains. No
//!    SCSI command tapectl issues, no device open, and therefore no
//!    interference with the st driver's single-open rule that
//!    `volume_verify` already works around.
//! 2. `sg_inq --page=0x80` on the sg node — the fallback when `vpd_pg80` is
//!    absent (not every driver/drive publishes it; the real HP LTO-6's
//!    behaviour here is unverified, see `tests/fixtures/drive_identity/README.md`).
//! 3. The `sg_logs` identity header — the first line of every page's stdout
//!    before issue #298, concatenated into `health_logs.raw_log` on every row
//!    written until then; since #298 (`--raw` prints none) the sweep renders
//!    it from one standard INQUIRY, byte-identical, as `raw_log`'s first line
//!    (`crate::tape::log_pages::inquiry_header`). It carries vendor/product/firmware (never the
//!    serial) and has been captured-but-unqueryable all along, exactly the
//!    `tape_alerts` shape of issue #107 and the ECC-parameter shape of #120.
//!    Used here only to fill a field sysfs did not yield, never to override
//!    one it did.
//!
//! **What is deliberately NOT an identity source.** MAM's `Density
//! vendor/serial number at last load` is the MEDIUM's lagging memory of a
//! drive, written by the cartridge, not a live read of the machine in front
//! of us. It is a genuine cross-check and belongs to the MAM journal
//! (ADR-0013 §5), never to the primary route.
//!
//! **The parse/IO split** is the one `parse_mam`/`read_mam`
//! ([`crate::tape::mam`]) and `parse_sg_logs_page`/`collect`
//! ([`crate::tape::health`]) already use: every parser here is pure and is
//! unit-tested from a recorded fixture string or byte slice, so no ungated
//! test opens a device node or reads `/sys`.
//!
//! **Identity capture is best-effort and non-fatal**, like the health
//! collection it rides on. A drive that yields no serial produces no row —
//! it is recorded as unknown by its absence, never as a fabricated or
//! inferred identity. That is the same honesty migration 009 gave
//! `tape_alerts`: NULL means "not recorded", and nothing backfills a guess.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{params, Connection};

use crate::config::LtoBackendConfig;
use crate::error::Result;

/// Where the kernel publishes per-device SCSI identity — and, beside it
/// under each node's `stats/`, the st driver's I/O counters
/// ([`crate::tape::st_stats`], issue #301).
pub(crate) const SCSI_TAPE_SYSFS_ROOT: &str = "/sys/class/scsi_tape";

/// What one contact learned about the drive it talked to.
///
/// Every field is `Option` for the reason the module doc gives: an
/// unidentifiable drive is recorded as unknown, never guessed. `serial` is
/// the load-bearing one — ADR-0013 §1 keys the row on it, so `None` there
/// means no row at all (see [`upsert`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DriveIdentity {
    /// SCSI Unit Serial Number (VPD page 0x80). The drive's identity, and
    /// the same string the by-id name carries: `scsi-XYZZY_A1-nst` is serial
    /// `XYZZY_A1`, which is why `CLAUDE.md` can tell an operator to resolve
    /// the real LTO-6 as `scsi-HUJ808A5L4-nst`.
    pub serial: Option<String>,
    pub vendor: Option<String>,
    pub model: Option<String>,
    /// Firmware revision **as observed on this contact**. It legitimately
    /// changes over a drive's life, and a firmware upgrade is exactly the
    /// kind of event a later error-rate change must be correlated against.
    pub firmware_rev: Option<String>,
}

impl DriveIdentity {
    /// Fill only the fields this identity does not already have from the
    /// `sg_logs` identity header (route 3 in the module doc).
    ///
    /// Never overrides a value sysfs yielded: sysfs is the kernel's own
    /// record of the INQUIRY response, the header is sg3-utils' rendering of
    /// it, and when they disagree that disagreement is a finding rather than
    /// something to silently resolve by last-writer-wins.
    pub fn backfill_from_sg_logs_header(&mut self, raw_log: &str) {
        let Some(header) = parse_sg_logs_identity_header(raw_log) else {
            return;
        };
        if self.vendor.is_none() {
            self.vendor = header.vendor;
        }
        if self.model.is_none() {
            self.model = header.model;
        }
        if self.firmware_rev.is_none() {
            self.firmware_rev = header.firmware_rev;
        }
    }
}

// ── Pure parsers ──────────────────────────────────────────────────────────

/// Parse the concatenated `vendor`/`model`/`rev` sysfs triple, in that
/// order — literally what `cat /sys/class/scsi_tape/nstN/device/{vendor,model,rev}`
/// prints, which is how the fixture was recorded.
///
/// Requires **exactly three lines**. Position is the only thing that
/// distinguishes the three fields, so a short read must not let `rev` land
/// in the model slot — [`read_identity`] therefore substitutes an empty line
/// for a file it could not read rather than dropping it.
///
/// Trimming is part of the parse, not an assumption: the kernel returns the
/// SCSI fixed-width fields with their space padding intact (`IBM     `,
/// `ULT3580-TD8     `), and the fixture preserves that padding so the trim is
/// tested. A field that is empty after trimming stays `None`; all three empty
/// yields `None` for the whole triple, since nothing was learned.
pub fn parse_sysfs_triple(raw: &str) -> Option<DriveIdentity> {
    let mut lines: Vec<&str> = raw.split('\n').collect();
    // A trailing newline produces one empty final element; the file's three
    // lines are what matter, not whether it ended with one.
    if lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.len() != 3 {
        return None;
    }
    let field = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let identity = DriveIdentity {
        serial: None,
        vendor: field(lines[0]),
        model: field(lines[1]),
        firmware_rev: field(lines[2]),
    };
    if identity == DriveIdentity::default() {
        return None;
    }
    Some(identity)
}

/// Parse a raw SCSI VPD page 0x80 (Unit Serial Number) into the serial.
///
/// Layout: byte 0 peripheral qualifier/device type, byte 1 page code (must
/// be `0x80`), bytes 2-3 page length big-endian, then that many bytes of
/// serial, space-padded.
///
/// **Every bound is checked and nothing panics.** These are bytes from a
/// device: a truncated read, a driver that published a different page, or a
/// length field that overruns the buffer must all return `None` so the
/// caller records nothing, which is the same discipline `RESTORE.sh`'s
/// `require_uint` applies to the numbers it reads off tape. `None` is also
/// the answer for a zero-length page and for a serial that is all padding —
/// both are "the drive declined to say", not an identity.
pub fn parse_vpd_page80(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes[1] != 0x80 {
        return None;
    }
    let len = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
    // `.get(..)` rather than an index: a declared length longer than the
    // buffer is exactly the malformed case, and it must not read past the
    // end.
    let serial = bytes.get(4..4 + len)?;
    let serial = String::from_utf8_lossy(serial);
    let serial = serial.trim();
    (!serial.is_empty()).then(|| serial.to_string())
}

/// Parse `sg_inq --page=0x80` output — the fallback route to the serial.
///
/// sg3-utils prints a `Unit serial number: <value>` line under its page
/// banner. Anything else yields `None`.
pub fn parse_sg_inq_serial(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        // The page banner ("VPD INQUIRY: Unit serial number page") contains
        // the same words but no colon-delimited value, so match on the
        // labelled form only.
        if let Some(value) = line.strip_prefix("Unit serial number:") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Parse the `sg_logs` identity header — the first line of every page's
/// stdout, and therefore a line already present in every `health_logs.raw_log`
/// ever written.
///
/// Fields are **whitespace-run delimited, not fixed-column**: sg_logs pads
/// each SCSI field to its width (vendor 8, product 16) and joins them with
/// two spaces, so the separator is always a run of two or more spaces while
/// a single space is part of a field. The two recorded drives prove the
/// widths differ per drive and that a model can contain a space —
/// `IBM       ULT3580-TD8       2160` versus
/// `HP        Ultrium 6-SCSI    35GD` — which is why splitting on columns
/// would get `Ultrium 6-SCSI` wrong.
///
/// Only the first content line is considered, and only if it has exactly
/// three fields. A page body line such as `Write error counter page  [0x2]`
/// also splits into fields, and mistaking it for an identity would invent a
/// drive named "Write error counter page". Lines skipped before the
/// candidate: blanks, the health reading's own `=== page 0xNN ===` markers, and a
/// recorded shell echo (`$ sg_logs ...`), which is how the newer fixtures
/// were captured.
pub fn parse_sg_logs_identity_header(raw: &str) -> Option<DriveIdentity> {
    let candidate = raw.lines().find(|line| {
        let t = line.trim();
        !t.is_empty() && !t.starts_with("=== page") && !t.starts_with("$ ")
    })?;
    let fields: Vec<&str> = candidate
        .split("  ")
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .collect();
    if fields.len() != 3 {
        return None;
    }
    Some(DriveIdentity {
        serial: None,
        vendor: Some(fields[0].to_string()),
        model: Some(fields[1].to_string()),
        firmware_rev: Some(fields[2].to_string()),
    })
}

// ── The thin I/O caller ───────────────────────────────────────────────────

/// Read this drive's identity, best-effort, from the backend **the caller
/// already holds**.
///
/// Taking the resolved `LtoBackendConfig` rather than a device string is the
/// whole point: issue #187 was this exact code path resolving the same
/// backend twice — once canonicalised, once by raw string — and silently
/// recording nothing when the two spellings disagreed. There is no lookup
/// here to disagree with anything.
///
/// Never fails: an unreadable sysfs node, a missing `vpd_pg80` and an absent
/// `sg_inq` all just leave fields `None`, and a `DriveIdentity` with no
/// serial records no row ([`upsert`]).
pub fn read_identity(backend: &LtoBackendConfig) -> DriveIdentity {
    read_identity_at(&backend.device_tape, Some(&backend.device_sg))
}

/// [`read_identity`] for a drive named by its nodes alone — `drive add`,
/// which has no backend yet (ADR-0012 item 219). `device_sg` is only the
/// serial's fallback route; `None` (or empty) skips it.
pub fn read_identity_at(device_tape: &str, device_sg: Option<&str>) -> DriveIdentity {
    let dir = sysfs_device_dir(device_tape);
    let mut identity = dir
        .as_deref()
        .and_then(read_sysfs_triple)
        .unwrap_or_default();

    identity.serial = dir
        .as_deref()
        .and_then(|d| std::fs::read(d.join("vpd_pg80")).ok())
        .as_deref()
        .and_then(parse_vpd_page80)
        .or_else(|| {
            // No sg node to ask (issue #431: undeclared and underivable).
            device_sg
                .filter(|sg| !sg.is_empty())
                .and_then(read_sg_inq_serial)
        });

    identity
}

/// The identity of the drive ATTACHED at `device_tape`, for `drive add`
/// (ADR-0012 item 219): `None` when the node does not exist on this machine.
///
/// The existence check is the point. [`sysfs_device_dir`] falls back to the
/// path's own basename, harmless where a configured backend names its own
/// drive and wrong here, where it would SELECT one: a misspelled or detached
/// `.../nst3` would read the real `nst3`'s model and declare the wrong
/// drive's generation ([`derive_sg_for`]'s reasoning). Read from sysfs, the
/// kernel's record of the drive's INQUIRY: no SCSI command is sent.
pub fn attached_identity(device_tape: &str) -> Option<DriveIdentity> {
    if !Path::new(device_tape).exists() {
        return None;
    }
    Some(read_identity_at(device_tape, None))
}

/// The LTO generation a drive's INQUIRY product string (its model) names
/// (ADR-0012 item 219), for `drive add`. `None` for a model tapectl does not
/// know, which then needs `--generation`.
///
/// - HP: `Ultrium N-SCSI` (the real LTO-6 is `Ultrium 6-SCSI`);
/// - IBM: `ULT3580-TDN` (full height) and `ULT3580-HHN` (half height), and
///   the `ULTRIUM-TDN`/`ULTRIUM-HHN` spelling older and OEM drives give;
/// - mhvtl emulates these (`ULT3580-TD8`, `ULT3580-TD6`, `Ultrium 5-SCSI`).
///
/// Case and the SCSI field's space padding are ignored. N must be a
/// generation tapectl knows (LTO-1 to LTO-10).
pub fn generation_from_model(model: &str) -> Option<crate::media::Generation> {
    let model = model.trim().to_ascii_uppercase();
    let digits = if let Some(rest) = model.strip_prefix("ULTRIUM ") {
        rest.strip_suffix("-SCSI")?
    } else {
        ["ULT3580-TD", "ULT3580-HH", "ULTRIUM-TD", "ULTRIUM-HH"]
            .iter()
            .find_map(|prefix| model.strip_prefix(prefix))?
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    crate::media::Generation::parse(&format!("LTO-{n}"))
}

/// The kernel's sysfs directory for the tape node `device_tape` names.
///
/// Canonicalises first so a by-id symlink — the RECOMMENDED form, per the
/// device-numbering hazard — resolves to the `/dev/nstN` whose basename
/// sysfs is keyed by, the same canonicalise-with-string-fallback dance
/// [`crate::config::device_matches`] already does. A canonicalize error is
/// not propagated: it falls back to the path's own basename, which is
/// correct whenever `device_tape` is already a plain node.
fn sysfs_device_dir(device_tape: &str) -> Option<PathBuf> {
    Some(sysfs_device_dir_for_node(&sysfs_node_name(device_tape)?))
}

/// The tape node's own sysfs directory under `root` — `<root>/nst0` for
/// `/dev/nst0` or any by-id symlink to it — resolved exactly as
/// [`sysfs_device_dir`] resolves it. `root` is [`SCSI_TAPE_SYSFS_ROOT`] in
/// production; the st statistics capture (issue #301) takes it as a
/// parameter so its tests read a fake tree and never the real `/sys`.
pub(crate) fn sysfs_node_dir(root: &Path, device_tape: &str) -> Option<PathBuf> {
    Some(root.join(sysfs_node_name(device_tape)?))
}

/// The basename sysfs keys a tape node by, after canonicalising (see
/// [`sysfs_device_dir`]).
fn sysfs_node_name(device_tape: &str) -> Option<String> {
    let canonical = std::fs::canonicalize(device_tape);
    Some(
        canonical
            .as_deref()
            .unwrap_or_else(|_| Path::new(device_tape))
            .file_name()?
            .to_str()?
            .to_string(),
    )
}

/// The sg node the kernel binds to `device_tape`'s st node — the one entry
/// of sysfs `device/scsi_generic/` — as `/dev/sgN`. Read from sysfs only: no
/// device is opened and no SCSI command is sent. `None` when it cannot be
/// proven (no such sysfs directory, e.g. a test's fake path, or not exactly
/// one entry), and a caller must then assume nothing either way.
pub fn sg_node_for_tape(device_tape: &str) -> Option<PathBuf> {
    sg_node_for_tape_under(Path::new(SCSI_TAPE_SYSFS_ROOT), device_tape)
}

/// [`sg_node_for_tape`] under an injectable sysfs `root` — [`SCSI_TAPE_SYSFS_ROOT`]
/// in production — so a test reads a fake tree and never the real `/sys`
/// (the seam [`sysfs_node_dir`] already gives the st statistics capture).
pub(crate) fn sg_node_for_tape_under(root: &Path, device_tape: &str) -> Option<PathBuf> {
    let dir = sysfs_node_dir(root, device_tape)?
        .join("device")
        .join("scsi_generic");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    if names.len() != 1 {
        return None;
    }
    Some(Path::new("/dev").join(names.remove(0)))
}

/// Issue #431: the sg node to DERIVE for a configured `device_tape` — the
/// kernel's binding ([`sg_node_for_tape`]), but only for a tape node that
/// exists. [`sysfs_node_name`] falls back to the path's own basename when it
/// cannot canonicalize, which is harmless for #329's check (it can only
/// refuse) and wrong for a derivation, which SELECTS a device: a dangling or
/// misspelled `.../nst3` would otherwise pick up the real drive `nst3`'s
/// sg node. A node that does not exist has no sysfs entry of its own, so a
/// detached drive derives nothing and is refused by name where it is needed.
pub fn derive_sg_for(device_tape: &str) -> Option<PathBuf> {
    derive_sg_for_under(Path::new(SCSI_TAPE_SYSFS_ROOT), device_tape)
}

/// [`derive_sg_for`] under an injectable sysfs `root`.
pub(crate) fn derive_sg_for_under(root: &Path, device_tape: &str) -> Option<PathBuf> {
    if !Path::new(device_tape).exists() {
        return None;
    }
    sg_node_for_tape_under(root, device_tape)
}

/// Issue #431: give a backend that does not declare `device_sg` the node the
/// kernel binds to its `device_tape` — one device path per drive, so a
/// `/dev/sgN` renumbering (a USB stick did it to home2's once) stops mattering.
///
/// Fills ONLY an empty `device_sg` (the state `#[serde(default)]` leaves when
/// the key is absent); a configured one is never touched, so an explicit
/// override still wins and [`sg_pairing_problem`] still judges it. Returns
/// whether it filled one ([`derive_sg_for`] decides what can be derived). When
/// the binding cannot be proven the field stays empty — a state every reader refuses by name through
/// [`sg_pairing_problem`], never one it uses.
pub fn fill_derived_sg(backend: &mut LtoBackendConfig) -> bool {
    fill_derived_sg_under(Path::new(SCSI_TAPE_SYSFS_ROOT), backend)
}

/// [`fill_derived_sg`] under an injectable sysfs `root`.
pub(crate) fn fill_derived_sg_under(root: &Path, backend: &mut LtoBackendConfig) -> bool {
    if !backend.device_sg.is_empty() {
        return false;
    }
    match derive_sg_for_under(root, &backend.device_tape) {
        Some(node) => {
            backend.device_sg = node.display().to_string();
            true
        }
        None => false,
    }
}

/// The ONE sentence for a drive that is not there (review 17 U1): no device
/// node exists where the command would open it, which is what a drive that
/// is switched off or unplugged looks like. Every command that opens a
/// drive says it at its first touch of the drive, before the open
/// ([`ensure_drive_answers`]); `drive poll`, which reads through the sg
/// node alone, says it of that node; `drive eject` reports it as its own
/// outcome.
///
/// `why` is the operating system's word for the missing node. The remedies
/// are the ones that are true for a drive that is off: nothing in the config
/// needs editing and no cartridge needs naming (the two the old messages
/// gave). Nor does it say what was recorded: that is the command's to know,
/// and a `collection run` has snapshotted and staged by then. Held by `tests/no_drive_answers.rs` (the words, and every
/// command) and `tests/runtime_text.rs` (worded here and nowhere else).
pub fn no_drive_answers(device: &str, why: &str) -> String {
    format!(
        "no drive answers at {device} ({why}): the drive is off, unplugged, or not at this \
         path. Switch it on and check its cable, then run this again; \
         `tapectl drive status --device {device}` shows what answers there."
    )
}

/// The operating system's reason when no node exists at `path`. `None` when
/// one does, and for any other failure to look (a permission on the way to
/// it, say): that is another fault, said where it is met.
pub fn node_absent(path: &str) -> Option<String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(e.to_string()),
        _ => None,
    }
}

/// A tape device node that is not there:
/// [`crate::error::TapectlError::NoDriveAnswers`]. One `stat`, no open, no
/// SCSI command, nothing recorded. Asked whoever calls; the commands ask
/// through [`ensure_drive_answers`].
pub fn drive_answers(device_tape: &str) -> Result<()> {
    match node_absent(device_tape) {
        Some(why) => Err(crate::error::TapectlError::NoDriveAnswers {
            device: device_tape.to_string(),
            why,
        }),
        None => Ok(()),
    }
}

/// Whether this process is the `tapectl` program, whose device paths name
/// real drives ([`the_program_drives_real_drives`]).
static REAL_DRIVES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Said once by the `tapectl` binary, before it runs a command: from here
/// on a device path is a real drive's, and one with no node is a drive that
/// is off ([`ensure_drive_answers`]).
///
/// Nothing else says it. The library's own callers of the write and read
/// paths, its tests above all, address the drive at paths that name no node
/// on purpose: a store or a fake stands in for it, or the test wants the
/// failure that follows. For them the first touch asks nothing, as before
/// review 17 U1, and what a command does at a path with no node stays what
/// those tests hold it to.
pub fn the_program_drives_real_drives() {
    REAL_DRIVES.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    static REAL_DRIVES_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only: while this lives, this test's thread asks as the program does.
#[cfg(test)]
pub(crate) struct AsTheProgram;

#[cfg(test)]
impl AsTheProgram {
    pub(crate) fn begin() -> Self {
        REAL_DRIVES_HERE.with(|c| c.set(true));
        AsTheProgram
    }
}

#[cfg(test)]
impl Drop for AsTheProgram {
    fn drop(&mut self) {
        REAL_DRIVES_HERE.with(|c| c.set(false));
    }
}

fn drives_are_real() -> bool {
    #[cfg(test)]
    if REAL_DRIVES_HERE.with(|c| c.get()) {
        return true;
    }
    REAL_DRIVES.load(std::sync::atomic::Ordering::Relaxed)
}

/// A command's first touch of its drive: refuse a tape device node that is
/// not there ([`drive_answers`]), before anything opens it. For the
/// `tapectl` program only ([`the_program_drives_real_drives`]).
///
/// Asked where the empty-drive check is and before it: after the command's
/// own fact checks (an unknown label, nothing staged and the like still say
/// their own reason first), before the chip read, the contact and the open.
/// - every WRITE path: [`crate::tape::media_detect::ensure_medium_loaded`];
/// - every READ path: `contact_runner::ReadCheck::check`, the one way a
///   read path reaches the drive;
/// - `drive cleaned`, before its identity read (`cli::drive`), when its sg
///   node is not there either.
///
/// A drive whose sg node is derived from the tape node has neither when it
/// is off, and the strict resolver, which always refused that, now refuses
/// it in the same sentence ([`crate::config::resolve_lto_backend`], with
/// [`drive_answers`]: it is a refusal either way, so it asks whoever
/// calls). `drive poll`, which reads through the sg node alone, asks of
/// that node, and `drive eject` words its own report with the sentence.
pub fn ensure_drive_answers(device_tape: &str) -> Result<()> {
    if !drives_are_real() {
        return Ok(());
    }
    drive_answers(device_tape)
}

/// Issue #431: the refusal for a backend whose `device_sg` is empty — the
/// config did not declare one and the kernel's binding for `device_tape`
/// could not be proven. Names the backend, why, and what to do; the
/// caller decides whether it refuses (a write, `drive poll`), warns and
/// proceeds as a no-backend read (`resolve_device`) or reports it
/// (`config check`).
///
/// A tape node that does not exist is a drive that is off (review 17 U1):
/// there is then nothing to set, and the text no longer says to write a
/// `/dev/sgN` number into the config, which moves at the next boot.
pub fn unresolved_sg_problem(backend: &LtoBackendConfig) -> String {
    let (name, tape) = (&backend.name, &backend.device_tape);
    if !Path::new(tape).exists() {
        return format!(
            "drive \"{name}\": device_sg is not set and cannot be derived from device_tape = \
             {tape} — it does not exist on this machine: the drive is off, unplugged, or not \
             at this path. The cartridge chip (MAM) and the drive's log pages are read \
             through the sg node, which tapectl derives once the drive answers there; \
             nothing needs setting meanwhile."
        );
    }
    format!(
        "drive \"{name}\": device_sg is not set and cannot be derived from device_tape = \
         {tape} — the kernel's sysfs does not name exactly one SCSI generic node for it (is \
         it a /dev/nstN tape node?). The cartridge chip (MAM) and the drive's log pages are \
         read through the sg node, so tapectl will not guess one. Set device_sg = \
         \"/dev/sgN\" in this [[backends.lto]] entry (`lsscsi -g` lists the nodes)."
    )
}

/// Issue #329: does `backend.device_sg` name the SAME drive as
/// `backend.device_tape`? A contact's drive identity is read through the
/// tape node's sysfs, but its MAM and log pages through `device_sg`, so a
/// config pairing a stable by-id `device_tape` with a `/dev/sgN` that moved
/// on a reboot mixes two drives in one contact row — and, on the write
/// path, binds and sizes a cartridge from another drive's chip.
///
/// `Some(problem)` when the mismatch is PROVEN (the kernel's binding is
/// readable and differs) or when `device_sg` is empty (issue #431: not
/// declared, and [`fill_derived_sg`] could not derive it at load); an
/// unprovable pairing of a configured node is `None`, never a refusal.
pub fn sg_pairing_problem(backend: &LtoBackendConfig) -> Option<String> {
    sg_pairing_problem_under(Path::new(SCSI_TAPE_SYSFS_ROOT), backend)
}

/// [`sg_pairing_problem`] under an injectable sysfs `root`
/// ([`SCSI_TAPE_SYSFS_ROOT`] in production), so a test proves a mispairing
/// from a fake tree and never reads the real `/sys`.
pub(crate) fn sg_pairing_problem_under(root: &Path, backend: &LtoBackendConfig) -> Option<String> {
    // Issue #431: an empty `device_sg` is "not declared and not derivable at
    // load" — no pairing exists to judge, and the one thing a caller must
    // never do is read a chip through it. Refused here so every gate that
    // already asks this question (writes, `drive poll`, the lenient read
    // path, `config check`) refuses it too.
    if backend.device_sg.is_empty() {
        return Some(unresolved_sg_problem(backend));
    }
    let bound = sg_node_for_tape_under(root, &backend.device_tape)?;
    pairing_problem(
        &backend.name,
        &backend.device_tape,
        &bound,
        &backend.device_sg,
    )
}

/// The comparison behind [`sg_pairing_problem`], split out so it is testable
/// without sysfs. `configured_sg` is resolved through symlinks first, so a
/// by-id spelling of the right node is not a mismatch.
fn pairing_problem(
    name: &str,
    device_tape: &str,
    bound: &Path,
    configured_sg: &str,
) -> Option<String> {
    let configured =
        std::fs::canonicalize(configured_sg).unwrap_or_else(|_| PathBuf::from(configured_sg));
    if configured == bound {
        return None;
    }
    Some(format!(
        "drive \"{name}\": device_sg = {configured_sg} is not the drive device_tape = \
         {device_tape} names — the kernel binds that tape node to {}. Its cartridge chip (MAM) \
         and log pages would be read from a different device (/dev/sgN numbering moves across \
         reboots). Set device_sg = \"{}\" in this [[backends.lto]] entry, or remove the \
         device_sg line and tapectl derives it from device_tape.",
        bound.display(),
        bound.display()
    ))
}

/// Build the sysfs device directory for a tape node name (`nst1`).
/// Split out from [`sysfs_device_dir`] so the path shape is testable
/// without a device node or a `/sys` read.
fn sysfs_device_dir_for_node(node: &str) -> PathBuf {
    Path::new(SCSI_TAPE_SYSFS_ROOT).join(node).join("device")
}

/// Read and parse the three sysfs identity files.
///
/// A file that cannot be read contributes an empty line rather than being
/// dropped — [`parse_sysfs_triple`] identifies its fields by position, so a
/// missing `model` must leave a hole, never shift `rev` into its place.
fn read_sysfs_triple(dir: &Path) -> Option<DriveIdentity> {
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    // The TRAILING newline is load-bearing: `parse_sysfs_triple` pops one
    // empty final element as the file's own trailing-newline artifact, so
    // without it an unreadable `rev` -- the LAST slot -- would be popped as
    // that artifact and collapse the triple to two lines, discarding the
    // vendor and model this read did get.
    let raw = format!(
        "{}\n{}\n{}\n",
        read("vendor").trim_end_matches('\n'),
        read("model").trim_end_matches('\n'),
        read("rev").trim_end_matches('\n'),
    );
    parse_sysfs_triple(&raw)
}

/// Fallback serial read: shell out to `sg_inq --page=0x80`.
fn read_sg_inq_serial(sg_device: &str) -> Option<String> {
    let output = crate::progress::waited(
        || format!("sg_inq --page=0x80 on {sg_device}"),
        || {
            Command::new("sg_inq")
                .arg("--page=0x80")
                .arg(sg_device)
                .output()
        },
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_sg_inq_serial(&String::from_utf8_lossy(&output.stdout))
}

// ── The record ────────────────────────────────────────────────────────────

/// Record this contact with the drive, keyed on serial: insert on first
/// sight, refresh on every later one. Returns the `drives.id`, which is what
/// migration 020's `cartridge_contacts` will take its foreign key from
/// (ADR-0013 §1).
///
/// **No serial means no row, and `Ok(None)`.** Not a composite key invented
/// from vendor + model + device path: two identical drives on one host would
/// collide under such a key and silently merge their histories, and a key
/// containing the device path would re-attribute every historical row the
/// day `/dev/nst0` and `/dev/nst1` swap across a reboot — which this VM's
/// own device-numbering hazard says is routine. An unidentifiable drive is
/// unknown, and unknown is recorded by absence.
///
/// The refresh uses `COALESCE(excluded.x, drives.x)` for the three
/// descriptive columns: a contact that yields a serial but no sysfs triple
/// (the `sg_inq` fallback path) must not erase what an earlier, fuller
/// contact recorded. A genuinely CHANGED value still lands — `excluded` is
/// non-NULL then — which is the point of keeping firmware here at all.
/// `first_seen` is never in the SET list; it is the one column that must not
/// move.
pub fn upsert(conn: &Connection, identity: &DriveIdentity) -> Result<Option<i64>> {
    let Some(serial) = identity.serial.as_deref() else {
        return Ok(None);
    };
    conn.execute(
        "INSERT INTO drives (serial, vendor, model, firmware_rev)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(serial) DO UPDATE SET
             vendor       = COALESCE(excluded.vendor, drives.vendor),
             model        = COALESCE(excluded.model, drives.model),
             firmware_rev = COALESCE(excluded.firmware_rev, drives.firmware_rev),
             last_seen    = datetime('now')",
        params![
            serial,
            identity.vendor,
            identity.model,
            identity.firmware_rev
        ],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM drives WHERE serial = ?1",
        params![serial],
        |row| row.get(0),
    )?;
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured 2026-09-22 from this VM's mhvtl drive at /dev/nst1 (/dev/sg1,
    // by-id `scsi-XYZZY_A1-nst`) — all three describe the SAME drive at the
    // same moment, which is what makes the agreement test below meaningful.
    // Provenance: tests/fixtures/drive_identity/README.md.
    const SYSFS: &str = include_str!("../../tests/fixtures/drive_identity/mhvtl_nst1_sysfs.txt");
    const VPD_PG80_HEX: &str =
        include_str!("../../tests/fixtures/drive_identity/mhvtl_nst1_vpd_pg80.hex");
    const SG_INQ: &str =
        include_str!("../../tests/fixtures/drive_identity/mhvtl_nst1_sg_inq_page80.txt");
    /// Same drive, same moment — the sg_logs capture whose line 2 is the
    /// identity header pre-#298 health collection concatenated into `raw_log`.
    const MHVTL_PAGE_02: &str =
        include_str!("../../tests/fixtures/sg_logs/mhvtl_ibm_td8_page_0x02.txt");
    /// A REAL HP LTO-6, recorded in a different session. Used for header
    /// parsing only — never cross-checked against the mhvtl fixtures above,
    /// which would assert that two different drives are one drive.
    const HP_PAGE_02: &str = include_str!("../../tests/fixtures/sg_logs/hp_lto6_page_0x02.txt");
    /// The older mhvtl capture, whose first line IS the identity header (no
    /// recorded shell echo) — the shape a real `raw_log` has.
    const PAGE_02_NO_ECHO: &str = include_str!("../../tests/fixtures/sg_logs/page_0x02.txt");

    /// ADR-0012 item 219: `drive add` reads the generation from the model
    /// string, every spelling the brief names, the recorded drives' among
    /// them; anything else is unknown (and needs `--generation`).
    #[test]
    fn the_generation_is_read_from_each_known_model_string() {
        use crate::media::Generation;
        for (model, want) in [
            ("Ultrium 6-SCSI", Generation::Lto6),
            ("Ultrium 6-SCSI    ", Generation::Lto6),
            ("ULTRIUM 8-SCSI", Generation::Lto8),
            ("Ultrium 5-SCSI", Generation::Lto5),
            ("ULT3580-TD8", Generation::Lto8),
            ("ULT3580-TD8     ", Generation::Lto8),
            ("ULT3580-TD6", Generation::Lto6),
            ("ULT3580-HH7", Generation::Lto7),
            ("ULT3580-HH9", Generation::Lto9),
            ("ULTRIUM-TD3", Generation::Lto3),
            ("ULTRIUM-HH6", Generation::Lto6),
            ("ult3580-td10", Generation::Lto10),
        ] {
            assert_eq!(generation_from_model(model), Some(want), "{model:?}");
        }
        for model in [
            "",
            "SDLT600",
            "Ultrium 6",
            "Ultrium -SCSI",
            "Ultrium 11-SCSI",
            "ULT3580-TD",
            "ULT3580-TD8X",
            // Type M media in an LTO-8 drive: the string names a medium, not
            // the drive's generation.
            "ULT3580-TD7-M8",
            "Ultrium 7-M8-SCSI",
            "ULT3592-TD8",
            "LTO-6 HH",
            "VIRTUAL-TAPE",
        ] {
            assert_eq!(generation_from_model(model), None, "{model:?}");
        }
        // The recorded drives: the mhvtl capture's sysfs model, the real HP's
        // sg_logs header.
        let mhvtl = parse_sysfs_triple(SYSFS).unwrap().model.unwrap();
        assert_eq!(generation_from_model(&mhvtl), Some(Generation::Lto8));
        let hp = parse_sg_logs_identity_header(HP_PAGE_02)
            .unwrap()
            .model
            .unwrap();
        assert_eq!(generation_from_model(&hp), Some(Generation::Lto6));
    }

    /// A node that does not exist identifies no drive: never another
    /// drive's sysfs entry by its basename.
    #[test]
    fn a_tape_node_that_does_not_exist_is_no_attached_drive() {
        assert_eq!(
            attached_identity("/nonexistent/tapectl-drive-add-test/nst0"),
            None
        );
    }

    /// Decode the one-line hex the `vpd_pg80` fixture is stored as (it was
    /// captured with `xxd -p`). Test-only: production reads the raw bytes.
    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        let hex: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    // ── sysfs triple ──────────────────────────────────────────────────

    #[test]
    fn sysfs_triple_parses_and_trims_the_scsi_padding() {
        let id = parse_sysfs_triple(SYSFS).expect("the recorded triple must parse");
        // Positive controls: the exact recorded values, padding removed.
        assert_eq!(id.vendor.as_deref(), Some("IBM"));
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(id.firmware_rev.as_deref(), Some("2160"));
        assert_eq!(id.serial, None, "the triple never carries a serial");
    }

    #[test]
    fn sysfs_fixture_still_contains_the_padding_the_parse_must_trim() {
        // Guards the fixture itself: if the padding is ever normalised away,
        // the trim above would pass without testing anything.
        assert!(
            SYSFS.contains("IBM     \n"),
            "fixture must preserve the SCSI space padding"
        );
    }

    #[test]
    fn sysfs_triple_of_wrong_line_count_is_none() {
        // A short read must not let `rev` land in the model slot.
        assert_eq!(parse_sysfs_triple("IBM     \nULT3580-TD8     \n"), None);
        assert_eq!(parse_sysfs_triple(""), None);
        assert_eq!(parse_sysfs_triple("IBM\nULT\n2160\nextra\n"), None);
    }

    /// The LAST slot is the one that breaks if the caller's empty-line
    /// substitution and the parser's trailing-newline strip collide: an
    /// unreadable `rev` must leave a hole, not discard the vendor and model
    /// that WERE read. This is the exact string `read_sysfs_triple` builds
    /// in that case.
    #[test]
    fn sysfs_triple_keeps_a_hole_when_the_last_field_was_unreadable() {
        let id = parse_sysfs_triple("IBM\nULT3580-TD8\n\n")
            .expect("an unreadable rev must not discard vendor and model");
        assert_eq!(id.vendor.as_deref(), Some("IBM"));
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(id.firmware_rev, None);
    }

    #[test]
    fn sysfs_triple_of_three_empty_lines_is_none() {
        assert_eq!(parse_sysfs_triple("\n\n\n"), None);
    }

    #[test]
    fn sysfs_triple_keeps_a_hole_where_a_field_was_unreadable() {
        let id = parse_sysfs_triple("IBM\n\n2160\n").expect("two fields is still an identity");
        assert_eq!(id.vendor.as_deref(), Some("IBM"));
        assert_eq!(id.model, None);
        assert_eq!(
            id.firmware_rev.as_deref(),
            Some("2160"),
            "rev must stay in the rev slot, not shift into model"
        );
    }

    // ── VPD page 0x80 ─────────────────────────────────────────────────

    #[test]
    fn vpd_page80_parses_the_recorded_serial() {
        let bytes = hex_to_bytes(VPD_PG80_HEX);
        // Positive control: the exact serial, not merely "some serial".
        assert_eq!(parse_vpd_page80(&bytes).as_deref(), Some("XYZZY_A1"));
    }

    #[test]
    fn vpd_page80_exact_length_buffer_parses_without_overreading() {
        let bytes = hex_to_bytes(VPD_PG80_HEX);
        assert_eq!(bytes.len(), 4 + 10, "fixture is header + a 10-byte serial");
        assert_eq!(parse_vpd_page80(&bytes).as_deref(), Some("XYZZY_A1"));
    }

    #[test]
    fn vpd_page80_short_buffer_is_none_not_a_panic() {
        assert_eq!(parse_vpd_page80(&[]), None);
        assert_eq!(parse_vpd_page80(&[0x01, 0x80, 0x00]), None);
    }

    #[test]
    fn vpd_page80_wrong_page_code_is_none() {
        // 0x83 is Device Identification, a different page entirely; its
        // payload is not a serial and must never be recorded as one.
        let mut bytes = hex_to_bytes(VPD_PG80_HEX);
        bytes[1] = 0x83;
        assert_eq!(parse_vpd_page80(&bytes), None);
    }

    #[test]
    fn vpd_page80_length_overrunning_the_buffer_is_none_not_a_panic() {
        let mut bytes = hex_to_bytes(VPD_PG80_HEX);
        bytes[2] = 0x00;
        bytes[3] = 0x14; // declares 20 bytes; 10 are present
        assert_eq!(parse_vpd_page80(&bytes), None);
    }

    #[test]
    fn vpd_page80_zero_length_or_all_padding_is_none() {
        assert_eq!(parse_vpd_page80(&[0x01, 0x80, 0x00, 0x00]), None);
        assert_eq!(
            parse_vpd_page80(&[0x01, 0x80, 0x00, 0x04, b' ', b' ', b' ', b' ']),
            None,
            "a serial that is all padding is the drive declining to say"
        );
    }

    // ── sg_inq fallback ───────────────────────────────────────────────

    #[test]
    fn sg_inq_parses_the_recorded_serial() {
        assert_eq!(parse_sg_inq_serial(SG_INQ).as_deref(), Some("XYZZY_A1"));
    }

    #[test]
    fn sg_inq_without_a_serial_line_is_none() {
        assert_eq!(
            parse_sg_inq_serial("VPD INQUIRY: Unit serial number page\n"),
            None,
            "the banner names the page but carries no value"
        );
        assert_eq!(parse_sg_inq_serial(""), None);
    }

    // ── sg_logs identity header ───────────────────────────────────────

    #[test]
    fn sg_logs_header_parses_the_mhvtl_drive() {
        let id = parse_sg_logs_identity_header(MHVTL_PAGE_02).expect("header must parse");
        assert_eq!(id.vendor.as_deref(), Some("IBM"));
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(id.firmware_rev.as_deref(), Some("2160"));
    }

    #[test]
    fn sg_logs_header_parses_a_real_hp_lto6_with_a_space_in_its_model() {
        // Different field widths AND a single space inside the model — the
        // reason this parses by whitespace runs rather than fixed columns.
        let id = parse_sg_logs_identity_header(HP_PAGE_02).expect("header must parse");
        assert_eq!(id.vendor.as_deref(), Some("HP"));
        assert_eq!(id.model.as_deref(), Some("Ultrium 6-SCSI"));
        assert_eq!(id.firmware_rev.as_deref(), Some("35GD"));
    }

    #[test]
    fn sg_logs_header_parses_from_a_raw_log_shaped_blob() {
        // The pre-#298 production shape: the page marker, then the page's
        // stdout, whose first line is the header. (Since #298 the header
        // precedes the first marker; `log_pages`' tests cover that shape.)
        let raw_log = format!("=== page 0x02 ===\n{PAGE_02_NO_ECHO}");
        let id = parse_sg_logs_identity_header(&raw_log).expect("header must parse");
        assert_eq!(id.vendor.as_deref(), Some("IBM"));
        assert_eq!(id.firmware_rev.as_deref(), Some("2160"));
    }

    #[test]
    fn sg_logs_body_without_a_header_is_none_not_an_invented_drive() {
        // Negative control with a positive twin above: the same page text
        // minus its identity line must yield nothing, rather than reading
        // "Write error counter page" as a vendor.
        let body: String = PAGE_02_NO_ECHO
            .lines()
            .skip(1)
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(
            body.contains("Write error counter page"),
            "positive control: the body we are feeding is real page text"
        );
        assert_eq!(parse_sg_logs_identity_header(&body), None);
    }

    #[test]
    fn backfill_never_overrides_what_sysfs_already_said() {
        let mut id = parse_sysfs_triple(SYSFS).unwrap();
        id.firmware_rev = None; // as if `rev` were unreadable
        id.backfill_from_sg_logs_header(HP_PAGE_02);
        assert_eq!(
            id.vendor.as_deref(),
            Some("IBM"),
            "sysfs wins over the header"
        );
        assert_eq!(id.model.as_deref(), Some("ULT3580-TD8"));
        assert_eq!(
            id.firmware_rev.as_deref(),
            Some("35GD"),
            "only the missing field is filled"
        );
    }

    // ── The agreement test (issue #295's acceptance) ──────────────────

    /// The sysfs triple, the `vpd_pg80` serial, the `sg_inq` fallback and
    /// the `sg_logs` header were all captured from ONE drive at one moment.
    /// Three independent routes to one identity; their disagreement would
    /// itself be a finding.
    ///
    /// Deliberately does NOT involve `hp_lto6_page_0x02.txt`: that is a
    /// different drive (HP/Ultrium 6-SCSI vs IBM/ULT3580-TD8), and asserting
    /// those agree would assert something false.
    #[test]
    fn every_identity_route_describes_the_same_mhvtl_drive() {
        let sysfs = parse_sysfs_triple(SYSFS).expect("sysfs triple");
        let header = parse_sg_logs_identity_header(MHVTL_PAGE_02).expect("sg_logs header");
        assert_eq!(sysfs.vendor, header.vendor);
        assert_eq!(sysfs.model, header.model);
        assert_eq!(sysfs.firmware_rev, header.firmware_rev);

        let from_vpd = parse_vpd_page80(&hex_to_bytes(VPD_PG80_HEX)).expect("vpd_pg80 serial");
        let from_sg_inq = parse_sg_inq_serial(SG_INQ).expect("sg_inq serial");
        assert_eq!(from_vpd, from_sg_inq);
        assert_eq!(from_vpd, "XYZZY_A1");

        // And the by-id name the operator resolves the drive by carries that
        // same serial verbatim — the third route, per the fixture README.
        assert_eq!(format!("scsi-{from_vpd}-nst"), "scsi-XYZZY_A1-nst");
    }

    // ── sysfs path shape (no `/sys` read, no device node) ─────────────

    /// Issue #329: a proven mismatch names both nodes and the fix; the same
    /// node, however spelled, is no problem. Pure: no sysfs, no device.
    #[test]
    fn pairing_problem_reports_a_proven_mismatch_only() {
        let bound = Path::new("/dev/sg-bound-fixture");
        assert_eq!(
            pairing_problem(
                "lto0",
                "/dev/tape/by-id/x-nst",
                bound,
                "/dev/sg-bound-fixture"
            ),
            None
        );
        let p = pairing_problem(
            "lto0",
            "/dev/tape/by-id/x-nst",
            bound,
            "/dev/sg-other-fixture",
        )
        .expect("a different sg node is a problem");
        assert!(p.contains("lto0"), "{p}");
        assert!(p.contains("/dev/sg-other-fixture"), "{p}");
        assert!(p.contains("device_sg = \"/dev/sg-bound-fixture\""), "{p}");
    }

    /// An unprovable binding (no sysfs directory for a fake node) is `None`:
    /// a pairing that cannot be checked is never reported as wrong.
    #[test]
    fn sg_node_for_tape_is_none_when_sysfs_cannot_prove_it() {
        assert_eq!(sg_node_for_tape("/dev/nst-no-such-node"), None);
        assert_eq!(sg_node_for_tape("memstore"), None);
    }

    // ── Issue #431: device_sg derived from device_tape ────────────────

    /// A fake sysfs tree: `<root>/<node>/device/scsi_generic/<sg>` for each
    /// `sg`. Directories stand in for the kernel's symlinks — `read_dir`
    /// lists the names either way. Touches no `/sys` and no device.
    fn fake_sysfs(root: &Path, node: &str, sgs: &[&str]) {
        let dir = root.join(node).join("device").join("scsi_generic");
        std::fs::create_dir_all(&dir).unwrap();
        for sg in sgs {
            std::fs::create_dir(dir.join(sg)).unwrap();
        }
    }

    /// A backend whose tape node is a path that cannot exist, so the
    /// basename fallback names the sysfs node and the REAL `/sys` never
    /// answers for it.
    fn backend_for(node: &str, device_sg: &str) -> LtoBackendConfig {
        LtoBackendConfig {
            name: "lto0".to_string(),
            device_tape: format!("/nonexistent/tapectl-sg-derive/{node}"),
            device_sg: device_sg.to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "50M".to_string(),
            post_warning_bytes: None,
        }
    }

    #[test]
    fn the_sg_node_is_the_one_entry_sysfs_binds_to_the_tape_node() {
        let tmp = tempfile::TempDir::new().unwrap();
        fake_sysfs(tmp.path(), "nst-fake-7", &["sg13"]);
        assert_eq!(
            sg_node_for_tape_under(tmp.path(), "/nonexistent/tapectl-sg-derive/nst-fake-7"),
            Some(PathBuf::from("/dev/sg13"))
        );
        // Another node under the same root is unaffected by it.
        assert_eq!(
            sg_node_for_tape_under(tmp.path(), "/nonexistent/tapectl-sg-derive/nst-fake-8"),
            None
        );
    }

    /// Not exactly one entry is not a proof, so it derives nothing.
    #[test]
    fn zero_or_two_sg_entries_derive_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        fake_sysfs(tmp.path(), "nst1", &[]);
        fake_sysfs(tmp.path(), "nst2", &["sg1", "sg2"]);
        for node in ["nst1", "nst2"] {
            assert_eq!(
                sg_node_for_tape_under(tmp.path(), &format!("/nonexistent/x/{node}")),
                None,
                "{node}"
            );
        }
    }

    #[test]
    fn an_absent_device_sg_is_derived() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sys = tmp.path().join("sys");
        fake_sysfs(&sys, "nst-fake-7", &["sg13"]);
        // The tape node exists (a plain file stands in for it; nothing opens it).
        let node = tmp.path().join("nst-fake-7");
        std::fs::File::create(&node).unwrap();
        let mut b = backend_for("nst-fake-7", "");
        b.device_tape = node.display().to_string();
        assert!(fill_derived_sg_under(&sys, &mut b));
        assert_eq!(b.device_sg, "/dev/sg13");
        // Nothing to fill the second time.
        assert!(!fill_derived_sg_under(&sys, &mut b));
    }

    /// A derivation SELECTS a device, so it needs a tape node that exists. A
    /// path that does not — a detached drive's dangling by-id link, a typo —
    /// must not borrow the sysfs entry of whatever real drive shares its
    /// basename (`canonicalize` failing falls back to the basename, which
    /// is fine for #329's refuse-only check and wrong here).
    #[test]
    fn a_tape_node_that_does_not_exist_derives_nothing_even_on_a_basename_match() {
        let tmp = tempfile::TempDir::new().unwrap();
        fake_sysfs(tmp.path(), "nst-fake-7", &["sg13"]);
        let mut b = backend_for("nst-fake-7", "");
        assert_eq!(
            sg_node_for_tape_under(tmp.path(), &b.device_tape),
            Some(PathBuf::from("/dev/sg13")),
            "positive control: the basename fallback does match the fake tree"
        );
        assert!(!fill_derived_sg_under(tmp.path(), &mut b));
        assert_eq!(b.device_sg, "");
        assert_eq!(derive_sg_for_under(tmp.path(), &b.device_tape), None);
    }

    /// The override stays: a configured node is never replaced by the
    /// derivation, even when sysfs names another (that is #329's refusal to
    /// make, at the gates, not the fill's to paper over).
    #[test]
    fn an_explicit_device_sg_wins_over_the_derivation() {
        let tmp = tempfile::TempDir::new().unwrap();
        fake_sysfs(tmp.path(), "nst-fake-7", &["sg13"]);
        let mut b = backend_for("nst-fake-7", "/dev/sg-explicit");
        assert!(!fill_derived_sg_under(tmp.path(), &mut b));
        assert_eq!(b.device_sg, "/dev/sg-explicit");
        let bound = sg_node_for_tape_under(tmp.path(), &b.device_tape).unwrap();
        assert!(
            pairing_problem(&b.name, &b.device_tape, &bound, &b.device_sg).is_some(),
            "the proven mismatch is still reported for the override"
        );
    }

    /// Absent and not provable: it stays EMPTY (never a guess) and the gate
    /// refuses it by name, with the way out.
    #[test]
    fn an_underivable_device_sg_stays_empty_and_is_refused_by_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut b = backend_for("nst-fake-7", "");
        assert!(!fill_derived_sg_under(tmp.path(), &mut b));
        assert_eq!(b.device_sg, "");

        let problem = sg_pairing_problem(&b).expect("an empty device_sg is a problem");
        assert!(problem.contains("drive \"lto0\""), "{problem}");
        assert!(problem.contains("device_sg is not set"), "{problem}");
        assert!(problem.contains(&b.device_tape), "{problem}");
        // The drive is not attached here, and the message says that: there
        // is then nothing to set (review 17 U1), and it does not say to
        // write a `/dev/sgN` number into the config.
        assert!(problem.contains("the drive is off, unplugged"), "{problem}");
        assert!(problem.contains("nothing needs setting"), "{problem}");
        assert!(!problem.contains("Set device_sg"), "{problem}");
        assert!(!problem.contains("lsscsi"), "{problem}");

        // A tape node that EXISTS and that the kernel binds no sg node to
        // (here, a plain file) is the case with something to set: the way
        // out is named.
        let node = tmp.path().join("nst-not-a-drive");
        std::fs::write(&node, b"").unwrap();
        b.device_tape = node.to_str().unwrap().to_string();
        assert!(!fill_derived_sg_under(tmp.path(), &mut b));
        let problem = sg_pairing_problem(&b).expect("an empty device_sg is a problem");
        assert!(problem.contains("device_sg is not set"), "{problem}");
        assert!(problem.contains("Set device_sg"), "{problem}");
        assert!(!problem.contains("the drive is off"), "{problem}");
    }

    /// Review 17 U1: the one sentence, and the check that raises it. A node
    /// that exists is never refused here, whatever it is.
    #[test]
    fn a_tape_node_that_is_not_there_is_no_drive_answering() {
        const NODE: &str = "/nonexistent/tapectl-sg-derive/nst-off";
        let why = node_absent(NODE).expect("the node is not there");
        assert_eq!(why, "No such file or directory (os error 2)");
        // The library's own callers are asked nothing at the first touch;
        // the program is.
        ensure_drive_answers(NODE).expect("not the program: nothing is asked");
        let _program = AsTheProgram::begin();
        let err = ensure_drive_answers(NODE).unwrap_err();
        assert!(
            matches!(&err, crate::error::TapectlError::NoDriveAnswers { device, .. } if device == NODE),
            "{err:?}"
        );
        assert_eq!(err.to_string(), no_drive_answers(NODE, &why));

        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        let file = file.to_str().unwrap();
        assert_eq!(node_absent(file), None);
        ensure_drive_answers(file).expect("a node that exists is not a drive that is off");
        drive_answers(file).expect("a node that exists is not a drive that is off");
        drop(_program);
        ensure_drive_answers(NODE).expect("and the test's thread is as it was");
    }

    /// A configured node is not judged empty: unprovable pairing is still
    /// `None` (nothing to compare against on a fake path).
    #[test]
    fn a_configured_device_sg_on_an_unprovable_node_is_no_problem() {
        let b = backend_for("nst-fake-7", "/dev/sg5");
        assert_eq!(sg_pairing_problem(&b), None);
    }

    #[test]
    fn sysfs_device_dir_for_node_is_the_kernels_layout() {
        assert_eq!(
            sysfs_device_dir_for_node("nst1"),
            Path::new("/sys/class/scsi_tape/nst1/device")
        );
    }

    #[test]
    fn sysfs_device_dir_falls_back_to_the_basename_when_canonicalize_fails() {
        // A path that cannot exist: canonicalize errors and the basename is
        // used, which is correct whenever `device_tape` is already a plain
        // node. Touches no device and no `/sys`.
        assert_eq!(
            sysfs_device_dir("/dev/nst-no-such-node"),
            Some(PathBuf::from(
                "/sys/class/scsi_tape/nst-no-such-node/device"
            ))
        );
    }

    /// Issue #301: the stats capture resolves the NODE directory (the
    /// parent of `device/` and `stats/`) under an injectable root, by the
    /// same canonicalise-with-basename-fallback rule. Pure: a fake root and
    /// a nonexistent device path.
    #[test]
    fn sysfs_node_dir_is_the_node_under_the_given_root() {
        assert_eq!(
            sysfs_node_dir(Path::new("/fake-root"), "/dev/nst-no-such-node"),
            Some(PathBuf::from("/fake-root/nst-no-such-node"))
        );
        // The same node the identity read uses, one level up.
        assert_eq!(
            sysfs_node_dir(Path::new(SCSI_TAPE_SYSFS_ROOT), "/dev/nst-no-such-node")
                .map(|d| d.join("device")),
            sysfs_device_dir("/dev/nst-no-such-node")
        );
    }

    // ── The record ────────────────────────────────────────────────────

    fn identity(serial: Option<&str>, firmware: &str) -> DriveIdentity {
        DriveIdentity {
            serial: serial.map(str::to_string),
            vendor: Some("IBM".into()),
            model: Some("ULT3580-TD8".into()),
            firmware_rev: Some(firmware.into()),
        }
    }

    #[test]
    fn upsert_records_the_drive_on_first_sight() {
        let conn = crate::db::open_memory().unwrap();
        let id = upsert(&conn, &identity(Some("XYZZY_A1"), "2160"))
            .unwrap()
            .expect("a serial must produce a row");

        let (serial, vendor, model, firmware): (String, String, String, String) = conn
            .query_row(
                "SELECT serial, vendor, model, firmware_rev FROM drives WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        // Positive control: the recorded serial, not merely a non-NULL one.
        assert_eq!(serial, "XYZZY_A1");
        assert_eq!(vendor, "IBM");
        assert_eq!(model, "ULT3580-TD8");
        assert_eq!(firmware, "2160");
    }

    #[test]
    fn upsert_on_a_second_sighting_updates_firmware_and_keeps_first_seen() {
        let conn = crate::db::open_memory().unwrap();
        let first = upsert(&conn, &identity(Some("XYZZY_A1"), "2160"))
            .unwrap()
            .unwrap();
        let first_seen: String = conn
            .query_row(
                "SELECT first_seen FROM drives WHERE id = ?1",
                params![first],
                |r| r.get(0),
            )
            .unwrap();

        // A firmware upgrade is exactly the event a later error-rate change
        // must be correlated against, so the new value must land.
        let second = upsert(&conn, &identity(Some("XYZZY_A1"), "2170"))
            .unwrap()
            .unwrap();
        assert_eq!(second, first, "one serial is one drive, not two rows");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let (firmware, still_first_seen): (String, String) = conn
            .query_row(
                "SELECT firmware_rev, first_seen FROM drives WHERE id = ?1",
                params![first],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(firmware, "2170");
        assert_eq!(
            still_first_seen, first_seen,
            "first_seen is the one column a later sighting must not move"
        );
    }

    #[test]
    fn upsert_never_erases_a_field_a_later_contact_could_not_read() {
        // The `sg_inq` fallback path yields a serial and nothing else. That
        // must not blank what a fuller contact already recorded.
        let conn = crate::db::open_memory().unwrap();
        upsert(&conn, &identity(Some("XYZZY_A1"), "2160")).unwrap();
        upsert(
            &conn,
            &DriveIdentity {
                serial: Some("XYZZY_A1".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let (vendor, firmware): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT vendor, firmware_rev FROM drives WHERE serial = 'XYZZY_A1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(vendor.as_deref(), Some("IBM"));
        assert_eq!(firmware.as_deref(), Some("2160"));
    }

    #[test]
    fn two_serials_are_two_drives() {
        let conn = crate::db::open_memory().unwrap();
        let a = upsert(&conn, &identity(Some("XYZZY_A1"), "2160"))
            .unwrap()
            .unwrap();
        let b = upsert(&conn, &identity(Some("HUJ808A5L4"), "35GD"))
            .unwrap()
            .unwrap();
        assert_ne!(a, b);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    /// The paired negative for `upsert_records_the_drive_on_first_sight`:
    /// a drive that yields no serial records NO row — never a row keyed on
    /// a guess — **and the health row is still written**. Health collection
    /// must not become conditional on identity succeeding.
    #[test]
    fn a_drive_with_no_serial_records_no_drive_row_and_still_writes_its_health_row() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('V-NOSERIAL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            [],
        )
        .unwrap();
        let vid = conn.last_insert_rowid();

        // Vendor and model are known; the serial is not. ADR-0013 §1: no
        // serial, no row.
        let recorded = upsert(&conn, &identity(None, "2160")).unwrap();
        assert_eq!(recorded, None);
        let drives: i64 = conn
            .query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
            .unwrap();
        assert_eq!(drives, 0, "an unidentified drive is unknown by absence");

        crate::tape::health::record(
            &conn,
            Some(vid),
            None,
            None,
            crate::tape::health::Reading::Verify,
            &crate::tape::health::HealthCounters::default(),
            "raw",
        )
        .unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM health_logs WHERE volume_id = ?1",
                params![vid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rows, 1,
            "the reading is still worth recording without an identified drive"
        );
    }
}
