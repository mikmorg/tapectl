//! Where a restore's slices come from when the cartridge in the drive cannot
//! give one (ADR-0012 item 101, issue #480).
//!
//! A restore reads its unit's slices off one cartridge. Copies are written
//! from one staging, so every copy carries the same ciphertext for a slice
//! (the same `sha256_encrypted`); a slice that fails its hash or will not
//! read on one cartridge is read from another that holds it. This module is
//! that: the [`Supply`] a restore reads every slice through.
//!
//! # What a slice read does
//!
//! 1. **Read it from the cartridge in the drive** — the one the restore was
//!    started on, or the last one a substitution moved to. The slice
//!    streams off the tape into a decrypt thread chunk by chunk
//!    ([`crate::crypto::chunks`]), each 64 KiB chunk authenticated before
//!    it is kept, and the whole ciphertext is hashed on the way. The
//!    authenticated plaintext is held in memory, whole: a slice's cut is at
//!    most `slice_size` (`volume-format-v3.md` §3.3), and the reader that
//!    follows ([`super::reader`]) cuts members out of it by their offsets.
//!    A clean read ends there.
//! 2. **A chunk that does not authenticate stops the delivery** at the
//!    chunk before it (never a byte of unauthenticated plaintext), and the
//!    tape is still read to its end for the hash. The cause is then known:
//!    a tape that would not read, a hash mismatch (the medium), or a bad
//!    chunk under a matching hash (the slice was bad when it was written, so
//!    every copy has it).
//! 3. **The plaintext already delivered stays delivered.** The next copy is
//!    decrypted from the start but its first `delivered` bytes are skipped:
//!    the ciphertext is identical, so those bytes are the same. That is what
//!    lets a second copy supply only what the first could not.
//! 4. **Another cartridge is asked for** — by label, sticker and chip
//!    serial — when a medium fault was the cause and the catalog knows
//!    another holder ([`crate::volume::slice_holders`], a range included
//!    from 1.7.0: item 101 sees ranges). The cartridge in the drive is kept
//!    as long as it holds what is wanted, so several bad slices in a row
//!    cost one swap, not one each. A cartridge that failed a slice at some
//!    offset is tried again only for what lies past that offset has been
//!    delivered by another.
//! 5. **No terminal, no swap**: with nobody to load a cartridge the read
//!    refuses by name, listing the holders, and `--yes` does not stand in
//!    for a person (it cannot load a cartridge).
//! 6. **Nothing can supply it, or the operator declined**: the slice is read
//!    once more from the cartridge in the drive with every bad chunk
//!    recorded as a *hole* ([`Mode::Tolerant`]), a byte range that holds no
//!    authentic byte, and the restore goes on. A hole is a range the reader
//!    skips (item 264: no reader zero-fills a lost slice and none feeds tar
//!    anything it did not authenticate): the placeholder that keeps the
//!    offsets of the bytes after it is held in memory only and is never
//!    handed to tar. Only what authenticates is ever fed.
//!
//! # A version across cartridges (#478)
//!
//! A restore of a version held across cartridges is planned before the first
//! slice is read ([`super::span`]): each slice's position names the volume it
//! is read from. When the next slice is planned on another cartridge than the
//! one in the drive, and the one in the drive does not hold it, that
//! cartridge is asked for as a substitute is (by label, sticker and chip
//! serial), with no damage behind it: the drive is released before the
//! prompt, the cartridge that is loaded is accepted only by its identity
//! check, and a slice is read from it only at a position the catalog records
//! at or before its tape's end (`volume-format-v3.md` §5.1, R1 and R5,
//! through [`crate::volume::slice_holders::holders_of`]). The reader keeps
//! tar waiting on its standard input across the swap, so the cartridges
//! feed one extraction. Such a prompt offers "I do not have it" (item 266,
//! R7): the restore then goes on with what it has and lists the rest.
//!
//! # What proves a slice whole
//!
//! A chunk's tag proves it was encrypted under the key its file's header
//! unwraps, at its index — not that the file is the slice the catalog
//! expected: any other age file to the same recipient authenticates in full.
//! So a slice is whole only by one of these:
//!
//! - **The ciphertext hash matched** (the clean path, and the only one that
//!   hashes nothing more): the bytes are the bytes written, whatever the
//!   reads that made them up, provided every read was the same age file.
//! - **The plaintext hash matched** the checksum recorded for the slice
//!   (`sha256_plain`, of the cut before compression), when the ciphertext's
//!   did not — a copy whose bad bytes lay in what another copy had already
//!   given. For a compressed staging the delivered bytes are the frame, so
//!   they are decoded first ([`SliceOut::cut`]) and the cut's hash is the
//!   one compared.
//!
//! Anything else is not whole. A read whose file is not the one that began
//! the slice (its header and nonce differ) is refused outright: chunks of
//! two files are never mixed. A plaintext that does not match is the wrong
//! slice: it is dropped and another copy tried, and with none the whole
//! slice is a hole. A slice that cannot be shown either way (holes; no
//! recorded checksum) is **unproven**: the restore records it ([`Damage`])
//! and judges the files in it one by one against their recorded checksums.
//!
//! # The contacts
//!
//! Every cartridge that is in the drive during a restore is a contact
//! (ADR-0013): its own `cartridge_contacts` row, its MAM reads journalled
//! against it, a health reading when it leaves, and the identity check
//! ([`super::corroborate_at_contact`], including #476's `requires` check)
//! on arrival. The restore's first contact is the caller's; the [`Supply`]
//! closes it when the cartridge leaves and opens one for each that arrives.
//! The closing `detail` of each says which slices it supplied.

use std::collections::HashMap;
use std::io::Write;
use std::ops::Range;

use age::secrecy::zeroize::Zeroizing;
use rusqlite::Connection;
use sha2::Digest;
use tracing::{info, warn};

use super::{Detachable, WritePositionInfo};
use crate::config::{Config, LtoBackendConfig};
use crate::crypto::chunks::{self, Next};
use crate::crypto::identity::AnyIdentity;
use crate::error::{Result, TapectlError};
use crate::pass_count::Sha256;
use crate::progress;
use crate::staging::pack::Algorithm;
use crate::store::{Store, TapeStore};
use crate::tape::contact::{self, ContactSite, Operation};
use crate::tape::contact_runner::{read_site, Ending, Follow, OpenContact, ReadCheck, Timings};
use crate::tape::mam::MamInfo;
use crate::tape::mam_journal::MamReads;
use crate::util::{HashingWriter, TruncatingWriter};
use crate::volume::slice_holders::{self, Holder, Shelf, Standing};

/// How the cartridge in the drive was told to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// Stop delivering at the first chunk that does not authenticate.
    Strict,
    /// Record a hole for each such chunk and go on.
    Tolerant,
}

/// What the operator answered when asked for a cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// It is loaded.
    Loaded,
    /// Do not swap: go on without it, leaving a hole.
    Skip,
    /// Give the restore up here.
    Stop,
}

/// A cartridge the restore asks the operator for.
#[derive(Debug, Clone)]
pub(crate) struct Want {
    /// Why this cartridge: the damaged slice, or the files to fill.
    pub why: String,
    /// What the cartridge is, in the operator's terms: its label, its
    /// sticker and chip serial, and that it holds what is wanted.
    pub holds: String,
    pub label: String,
    /// The drive, as the operator named it.
    pub device: String,
    /// What `Skip` would do, in the prompt's words; `None` when the restore
    /// cannot go on without the cartridge (the next one of a version read
    /// across cartridges), and "skip" is then not offered.
    pub skip_means: Option<&'static str>,
}

impl Want {
    /// The lines the operator reads before the answer is asked for.
    pub(crate) fn lines(&self) -> Vec<String> {
        vec![self.why.clone(), self.holds.clone()]
    }
}

/// `L6-0002 holds an identical copy (cartridge ABC, chip serial XYZ).` and,
/// for a volume a verify proved bad, that it is the last resort.
fn holds_line(label: &str, shelf: &Shelf, what: &str, quarantined: bool) -> String {
    let mut line = format!("{label} holds {what} ({}).", shelf.describe());
    if quarantined {
        line.push_str(
            " It is quarantined (a verify proved its medium bad), so it is the last resort.",
        );
    }
    line
}

/// The drive end of a restore: the cartridge in it, and the person at it.
///
/// One trait for both because they are one situation — the drive is released
/// so the cartridge can come out, the operator is asked, and the drive is
/// opened on what went in — and a test scripts the two together. Production
/// is [`DeviceBay`]; a restore handed only a store ([`FixedBay`]) has no
/// changer and no person, so it never swaps.
pub(crate) trait Bay {
    /// The store over the cartridge in the drive.
    fn store(&mut self) -> &mut dyn Store;
    /// Close the device so the cartridge can be taken out (`tapectl drive
    /// eject`, or the button): the st driver allows one open at a time.
    fn release(&mut self);
    /// Open the drive on whatever is loaded now, reading its MAM first as
    /// every read path does ([`crate::volume::binding::loaded_medium`]).
    fn load<'c, 'a>(&mut self, conn: &'c Connection, config: &'a Config)
        -> Result<Arrival<'c, 'a>>;
    /// Whether a person can be asked to change the cartridge.
    fn attended(&self) -> bool;
    /// Show `want` and read the answer.
    fn ask(&mut self, want: &Want) -> Answer;
}

/// What loading a cartridge learned about it before its store opened: the
/// MAM reads (journalled against the contact when it opens) and the medium
/// they described.
pub(crate) struct Arrival<'c, 'a> {
    reads: Option<MamReads<'c>>,
    observed: Option<(&'a LtoBackendConfig, MamInfo)>,
}

impl<'c, 'a> Arrival<'c, 'a> {
    /// A cartridge nothing was read from: no configured drive (the DR
    /// machine), or a test.
    #[cfg(test)]
    pub(crate) fn unread() -> Self {
        Arrival {
            reads: None,
            observed: None,
        }
    }

    pub(crate) fn read(
        reads: MamReads<'c>,
        observed: Option<(&'a LtoBackendConfig, MamInfo)>,
    ) -> Self {
        Arrival {
            reads: Some(reads),
            observed,
        }
    }

    pub(crate) fn with_site<R>(
        &self,
        config: &Config,
        operation: Operation,
        device: &str,
        f: impl FnOnce(&ContactSite<'_>) -> R,
    ) -> R {
        f(&read_site(
            config,
            operation,
            device,
            self.observed.as_ref(),
            self.reads.as_ref(),
        ))
    }
}

/// The restore handed one store and nothing else: the cartridge in it is the
/// only one there will ever be.
pub(crate) struct FixedBay<'s>(pub &'s mut dyn Store);

impl Bay for FixedBay<'_> {
    fn store(&mut self) -> &mut dyn Store {
        self.0
    }
    fn release(&mut self) {}
    fn load<'c, 'a>(&mut self, _: &'c Connection, _: &'a Config) -> Result<Arrival<'c, 'a>> {
        Err(TapectlError::Other(
            "this restore has no drive to load another cartridge into".into(),
        ))
    }
    fn attended(&self) -> bool {
        false
    }
    fn ask(&mut self, _: &Want) -> Answer {
        Answer::Stop
    }
}

/// The real drive: swaps by closing the device, asking on the terminal and
/// opening it again, as `volume compact` does between its steps.
pub(crate) struct DeviceBay<'a> {
    pub device: &'a str,
    pub block_size: usize,
    pub operation: Operation,
    /// `None` between a release and the next load.
    pub store: Option<TapeStore>,
}

impl Bay for DeviceBay<'_> {
    fn store(&mut self) -> &mut dyn Store {
        self.store
            .as_mut()
            .expect("the drive is open whenever a restore reads from it")
    }

    fn release(&mut self) {
        self.store = None;
    }

    fn load<'c, 'a>(
        &mut self,
        conn: &'c Connection,
        config: &'a Config,
    ) -> Result<Arrival<'c, 'a>> {
        // The same two reads every read path takes before its store opens
        // (issue #166, #297): refuse a medium this drive cannot read, then
        // learn the cartridge's serial.
        let check = ReadCheck::check(conn, config, self.operation, self.device)?;
        let (store, observed) = check.open(self.block_size)?.into_store();
        self.store = Some(store);
        Ok(Arrival::read(check.into_reads(), observed))
    }

    fn attended(&self) -> bool {
        crate::cli::consent::stdin_is_terminal()
    }

    fn ask(&mut self, want: &Want) -> Answer {
        for line in want.lines() {
            progress::stderr_println(&line);
        }
        progress::stderr_println(&match want.skip_means {
            Some(skip) => format!(
                "Unload the cartridge in {} (`tapectl drive eject`), load {}, and press Enter. \
                 Type \"skip\" to {skip}, or \"stop\" to give up (what is restored so far \
                 stays).",
                want.device, want.label
            ),
            None => format!(
                "Unload the cartridge in {} (`tapectl drive eject`), load {}, and press Enter. \
                 Type \"stop\" to give up (what is restored so far stays).",
                want.device, want.label
            ),
        });
        let _wait = progress::wait(|| format!("for the operator to load {}", want.label));
        eprint!("> ");
        let _ = std::io::stderr().flush();
        loop {
            let mut input = String::new();
            match std::io::stdin().read_line(&mut input) {
                Ok(0) | Err(_) => return Answer::Stop,
                Ok(_) => match parse_answer(&input) {
                    Some(answer) => return answer,
                    None => {
                        progress::stderr_println(&format!(
                            "Not understood: press Enter when the cartridge is loaded, or type \
                             {}\"stop\" to give up.",
                            if want.skip_means.is_some() {
                                "\"skip\", or "
                            } else {
                                ""
                            }
                        ));
                        eprint!("> ");
                        let _ = std::io::stderr().flush();
                    }
                },
            }
        }
    }
}

/// An operator's line, as an [`Answer`]: Enter (or "loaded", "y") is the
/// cartridge; "skip" goes on without it; "stop" (or "quit", "q") gives up.
/// Anything else is `None`: the prompt asks again, so a typo never abandons a
/// restore that may have run for hours (ADR-0012 item 358, Q85).
pub(crate) fn parse_answer(line: &str) -> Option<Answer> {
    match line.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" | "ok" | "loaded" | "done" => Some(Answer::Loaded),
        "s" | "skip" => Some(Answer::Skip),
        "stop" | "quit" | "q" => Some(Answer::Stop),
        _ => None,
    }
}

/// One slice's plaintext, held in memory, open across every attempt to fill
/// it: what an earlier cartridge delivered stays delivered while a later one
/// supplies the rest. The bytes are the age plaintext, which for a compressed
/// staging is the frame ([`SliceOut::cut`] decodes it).
pub(super) struct SliceOut {
    slice_number: i64,
    /// The compression the slice's staging was packed with, for the proof.
    compression: Option<Algorithm>,
    /// What the slice's cut is recorded to be, bounding what a frame may
    /// decode to.
    cut_bytes: u64,
    /// Plaintext bytes accounted for so far — authentic, or a hole's
    /// placeholder zeros (never handed to tar: [`SliceOut::holes`] says where).
    bytes: Vec<u8>,
    /// The spans of `bytes` that are holes.
    holes: Vec<Range<u64>>,
    /// Zero bytes of holes held.
    hole_bytes: u64,
    /// The most plaintext the slice may hold: what [`SliceOut::reserve`] made
    /// room for. A hole may not run past it (#594 4-7).
    limit: u64,
    /// Set when a read found the age file longer than `limit`: the slice is
    /// bad, by this name, and the read stops ([`Supply::salvage`] says so).
    overrun: Option<String>,
    /// Reads begun on this slice, from any cartridge.
    attempts: u32,
    /// The age file (header and nonce) that delivered this slice's first
    /// bytes. Every later read must be that same file: chunks authenticate
    /// under whatever key their own header unwraps, so a second file to the
    /// same recipient would otherwise mix in silently.
    bound: Option<Vec<u8>>,
}

impl SliceOut {
    pub(super) fn new(slice_number: i64, compression: Option<Algorithm>, cut_bytes: u64) -> Self {
        SliceOut {
            slice_number,
            compression,
            cut_bytes,
            bytes: Vec::new(),
            holes: Vec::new(),
            hole_bytes: 0,
            limit: u64::MAX,
            overrun: None,
            attempts: 0,
            bound: None,
        }
    }

    /// Plaintext bytes accounted for so far, authentic or a hole's.
    fn delivered(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// A read of this slice is starting.
    fn begin_attempt(&mut self) {
        self.attempts += 1;
    }

    /// Tie this slice to the age file whose header and nonce are `header`,
    /// unless it is already tied to one.
    fn bind(&mut self, header: &[u8]) {
        if self.bound.is_none() {
            self.bound = Some(header.to_vec());
        }
    }

    /// sha256 of the slice's cut as delivered (holes included, as zeros): of
    /// the bytes themselves, or, for a compressed staging, of what the frame
    /// decodes to, hashed as the decoder produces it (no second copy of the
    /// cut is held). `None` when the frame does not decode to a whole cut of
    /// the recorded size.
    fn plain_digest(&self) -> Option<[u8; 32]> {
        match self.compression {
            None => {
                let mut hasher = Sha256::new();
                hasher.update(&self.bytes);
                Some(hasher.finalize().into())
            }
            Some(algorithm) => super::decode::digest(algorithm, &self.bytes, self.cut_bytes),
        }
    }

    /// How many plaintext bytes this slice is expected to hold, from the
    /// catalog: the recorded cut for an uncompressed staging; for a
    /// compressed one the frame, which is not recorded, taken from the
    /// slice's encrypted size less age's 16-byte tag per 64 KiB chunk. That
    /// leaves only the age header and nonce (a few hundred bytes) over the
    /// frame's true length, an upper bound within them.
    fn expected_bytes(&self, encrypted_bytes: u64) -> u64 {
        match self.compression {
            None => self.cut_bytes,
            Some(_) => encrypted_bytes.saturating_sub(
                encrypted_bytes.div_ceil(chunks::ENCRYPTED_CHUNK as u64)
                    * (chunks::ENCRYPTED_CHUNK - chunks::CHUNK) as u64,
            ),
        }
    }

    /// Make the one allocation the plaintext needs, at its exact size, so no
    /// write grows the buffer by doubling (#571, ADR-0012 item 298). `Err`
    /// says why when the size cannot be allocated (a corrupt catalog row).
    fn reserve(&mut self, expected: u64) -> std::result::Result<(), String> {
        let want = usize::try_from(expected).unwrap_or(usize::MAX);
        let more = want.saturating_sub(self.bytes.len());
        self.bytes.try_reserve_exact(more).map_err(|e| {
            format!(
                "the {expected} bytes the catalog records for it cannot be held in memory ({e})"
            )
        })?;
        self.limit = expected;
        Ok(())
    }

    /// A hole of `len` bytes, as [`SliceOut::hole`], unless the slice would
    /// then hold more than was reserved for it. The tolerant read of a sole
    /// copy counts every chunk of `encrypted_bytes` the tape file does not
    /// have as a hole, so a corrupt `encrypted_bytes` on an uncompressed
    /// staging (whose reservation is its cut) would otherwise grow the buffer
    /// without bound, and an allocation that fails aborts the process (item
    /// 298, #594 4-7). `Err` says why the slice is bad.
    fn try_hole(&mut self, len: u64) -> std::result::Result<(), String> {
        if self.delivered().saturating_add(len) > self.limit {
            return Err(format!(
                "its age file is longer than the {} bytes the catalog records for the slice \
                 (more than it can hold): the catalog's size for it is wrong",
                self.limit
            ));
        }
        self.hole(len);
        Ok(())
    }

    /// Start the slice over: what was written is not to be kept (it is not
    /// the slice the catalog expects), so no read of it counts.
    fn reset(&mut self) {
        self.bytes.clear();
        self.holes.clear();
        self.hole_bytes = 0;
        self.bound = None;
    }

    fn write(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// A hole of `len` bytes: the place of a chunk that did not
    /// authenticate. Recorded as a range; the placeholder zeros that keep
    /// the offsets of what follows are held here and never fed to tar.
    fn hole(&mut self, len: u64) {
        let start = self.delivered();
        if len > 0 {
            self.holes.push(start..start + len);
        }
        self.bytes.resize(self.bytes.len() + len as usize, 0);
        self.hole_bytes += len;
    }
}

/// How one slice read ended: the plaintext, and where it is not authentic.
#[derive(Debug, Clone, Default)]
pub(super) struct SliceRead {
    /// Plaintext bytes that authenticated.
    pub authentic_bytes: u64,
    /// The plaintext as delivered: the cut, or for a compressed staging the
    /// frame. A hole's bytes are placeholders.
    pub bytes: Vec<u8>,
    /// The byte ranges of `bytes` that are holes, in order.
    pub holes: Vec<Range<u64>>,
    /// Why the slice was not read at all: it is on a cartridge the restore
    /// was not given (item 266: nobody at the terminal to load it, or the
    /// answer "I do not have it"). Not damage: R6 says a slice that is on
    /// another tape is never reported as damaged.
    pub unavailable: Option<String>,
    /// Why the slice is bad before a byte of it was read: the memory for its
    /// recorded size cannot be had (a corrupt catalog row). Nothing was read;
    /// the slice is bad, and the restore goes on without it.
    pub bad: Option<String>,
}

/// Why a slice could not be had from the cartridge it was read from.
#[derive(Debug)]
enum Defect {
    /// The tape would not read it.
    Read(TapectlError),
    /// What came off the tape does not hash to what was written.
    Hash { actual: String },
    /// A chunk failed authentication although the hash matched: the slice
    /// was bad when it was written, so every copy is.
    Chunk,
    /// This copy is a different age file (another header and nonce) from the
    /// part of the slice already delivered: chunks of two files are never
    /// mixed into one slice, however well each authenticates.
    OtherFile,
}

impl Defect {
    /// Whether another copy can help: a medium fault, not a slice that was
    /// bad before it was written.
    fn substitutable(&self) -> bool {
        !matches!(self, Defect::Chunk)
    }

    fn describe(&self, wp: &WritePositionInfo) -> String {
        match self {
            Defect::Read(e) => format!("slice {} could not be read: {e}", wp.slice_number),
            Defect::Hash { actual } => format!(
                "slice {} checksum mismatch on tape: expected {}..., got {}...",
                wp.slice_number,
                &wp.sha256_encrypted[..wp.sha256_encrypted.len().min(16)],
                &actual[..actual.len().min(16)],
            ),
            Defect::Chunk => format!(
                "slice {}: a chunk failed authentication under a matching checksum — the slice \
                 was already damaged when it was written",
                wp.slice_number
            ),
            Defect::OtherFile => format!(
                "slice {} on this copy is a different age file (another header and nonce) from \
                 the part of the slice already read, so chunks of the two are never mixed",
                wp.slice_number
            ),
        }
    }
}

/// One slice supplied from a cartridge other than the one it was meant to
/// come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substitution {
    pub slice_number: i64,
    /// The volume the slice was read from instead.
    pub supplied_by: String,
    /// The volume it was damaged on.
    pub damaged_on: String,
    pub reason: String,
}

/// A slice the restore could not prove whole: some of its chunks written as
/// holes, or every chunk authentic but the slice not shown to be the one the
/// catalog recorded. Either way the files in it are checked one by one
/// against their recorded checksums before the restore is called whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Damage {
    pub slice_number: i64,
    pub volume: String,
    pub reason: String,
    /// Plaintext byte ranges of the slice, written as zeros. Empty for a
    /// slice that is only unproven.
    pub holes: Vec<Range<u64>>,
}

impl Damage {
    /// One line for the restore's account of what it could not vouch for.
    pub(crate) fn describe(&self) -> String {
        if self.holes.is_empty() {
            return format!(
                "slice {} on {}: unproven, not shown to be the slice the catalog recorded — {}",
                self.slice_number, self.volume, self.reason
            );
        }
        let bytes: u64 = self.holes.iter().map(|r| r.end - r.start).sum();
        let ranges: Vec<String> = self
            .holes
            .iter()
            .take(8)
            .map(|r| format!("{}..{}", r.start, r.end))
            .collect();
        format!(
            "slice {} on {}: {} hole(s), {bytes} byte(s) in all, at plaintext byte(s) \
             {}{} — {}; the members they touch are left out, and the slice as a whole is \
             unproven, since a copy with holes cannot be checked against its recorded checksum",
            self.slice_number,
            self.volume,
            self.holes.len(),
            ranges.join(", "),
            if self.holes.len() > ranges.len() {
                ", ..."
            } else {
                ""
            },
            self.reason
        )
    }
}

/// One cartridge's stay in the drive during a restore.
struct Presence<'c, 'a> {
    volume_id: Option<i64>,
    label: String,
    /// `None` once the contact is closed.
    guard: Option<OpenContact<'c>>,
    site: PresenceSite<'c, 'a>,
    /// What happened to slices here, for the contact's closing detail.
    notes: Vec<String>,
}

enum PresenceSite<'c, 'a> {
    /// The caller's: the restore's first cartridge.
    Given(ContactSite<'a>),
    /// Opened here, for a cartridge that was swapped in.
    Arrived(Box<Arrival<'c, 'a>>),
}

impl PresenceSite<'_, '_> {
    fn with<R>(
        &self,
        config: &Config,
        operation: Operation,
        device: &str,
        f: impl FnOnce(&ContactSite<'_>) -> R,
    ) -> R {
        match self {
            PresenceSite::Given(site) => f(site),
            PresenceSite::Arrived(arrival) => arrival.with_site(config, operation, device, f),
        }
    }
}

impl Presence<'_, '_> {
    /// Close the contact and take the cartridge's one health reading. The
    /// reading is taken with the cartridge still in the drive.
    fn close(
        &mut self,
        conn: &Connection,
        config: &Config,
        operation: Operation,
        device: &str,
        outcome: Option<&TapectlError>,
    ) -> Option<i64> {
        let open = self.guard.take()?;
        let contact_id = open.id();
        let mut follow = PresenceFollow {
            notes: &self.notes,
            outcome,
            volume_id: self.volume_id,
        };
        self.site.with(config, operation, device, |site| {
            open.end(conn, site, &mut Ok(()), &mut follow, Timings::None);
        });
        contact_id
    }
}

/// A cartridge's stay closes with the restore's outcome and what happened to
/// slices here ([`detail_of`]), and its reading names the volume the
/// presence is of.
struct PresenceFollow<'n> {
    notes: &'n [String],
    outcome: Option<&'n TapectlError>,
    volume_id: Option<i64>,
}

impl Follow<()> for PresenceFollow<'_> {
    fn ending(&self, _r: &Result<()>) -> Ending {
        Ending {
            outcome: match self.outcome {
                None => contact::OUTCOME_OK,
                Some(_) => contact::OUTCOME_FAILED,
            },
            detail: detail_of(self.notes, self.outcome),
        }
    }

    fn names(&self, _r: &Result<()>, _contact_volume: Option<i64>) -> (Option<i64>, Option<i64>) {
        (self.volume_id, None)
    }
}

fn detail_of(notes: &[String], outcome: Option<&TapectlError>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = outcome {
        parts.push(e.to_string());
    }
    parts.extend(notes.iter().cloned());
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Where the next read of a slice is to come from.
enum Choice {
    /// The cartridge in the drive, at this tape file.
    Here(u32),
    /// The cartridge the plan reads this slice from, which is not the one in
    /// the drive, and nothing has failed (#478): the next cartridge of a
    /// version read across cartridges, or the one a substitution left to go
    /// back to.
    Next(Holder),
    /// Another cartridge, which has to be asked for.
    Elsewhere(Holder),
    /// No cartridge the catalog knows of that has not already failed.
    Nowhere,
}

/// How a swap ended.
#[derive(Debug)]
pub(crate) enum Changed {
    /// The cartridge asked for is in the drive and passed its identity check.
    Loaded,
    /// The operator said to go on without it; the cartridge that was in the
    /// drive is back in it.
    Declined,
    /// The operator gave the restore up at the prompt ([`Answer::Stop`], or
    /// a "skip" where there is no going on without it): the error the
    /// restore ends with. Nothing else is asked for (R13).
    Stopped(TapectlError),
}

/// What a slice's plaintext shows when its ciphertext hash could not.
///
/// Every chunk authenticating proves only that each was encrypted under some
/// key this identity unwraps: a different age file to the same recipient
/// does that in full. The recorded `sha256_plain` is what binds the bytes to
/// the slice that was written.
#[derive(Debug, PartialEq, Eq)]
enum Proof {
    /// The plaintext hashes to the recorded checksum.
    Whole,
    /// It hashes to something else: authentic bytes, but not this slice.
    Wrong,
    /// Neither can be said, and why.
    Unproven(&'static str),
}

/// Test the plaintext written to `out` against `wp`'s recorded checksum.
fn prove_plaintext(wp: &WritePositionInfo, out: &SliceOut) -> Result<Proof> {
    let Ok(recorded) = crate::db::files::sha256_from_hex(&wp.sha256_plain) else {
        return Ok(Proof::Unproven(
            "no plaintext checksum is recorded for the slice",
        ));
    };
    Ok(match out.plain_digest() {
        Some(got) if got == recorded => Proof::Whole,
        // A frame that does not decode to a whole cut of the recorded size
        // is no more the slice than a cut that hashes to something else.
        Some(_) | None => Proof::Wrong,
    })
}

/// What the decrypt thread of one attempt ended on.
struct Ended {
    /// Strict mode stopped at a chunk that did not authenticate.
    stopped: bool,
    /// The file is a different age file from the one that delivered this
    /// slice's first bytes: nothing of it was written.
    other_file: bool,
    /// The file could not be opened as an age file for these identities.
    open_error: Option<TapectlError>,
}

/// What became of a slice that was asked for.
enum Fate {
    /// It was read: whole, or with holes recorded for what no copy gave.
    Read,
    /// It is on a cartridge the restore was not given (item 266, R6).
    Unavailable(String),
    /// Nothing could read it, as a whole: its age header would not open, or
    /// no cartridge is left to read it from. Its members are left out and
    /// listed and the restore goes on (item 264).
    Bad(String),
}

/// One attempt at a slice, classified.
enum Attempt {
    /// Every chunk the slice still lacked authenticated and was kept.
    Complete,
    /// It stopped, and why.
    Stopped(Defect),
    /// Every chunk the slice lacked authenticated and was kept, but the
    /// copy does not hash and the plaintext could not be shown to be the
    /// slice (and why). The slice is delivered in full; only a copy that
    /// hashes as written could still prove it.
    Unproven(Defect, &'static str),
}

/// The restore's reads of slices: the cartridge in the drive, what it has
/// supplied, and what to do when it cannot supply one.
pub(crate) struct Supply<'c, 's, 'b> {
    conn: &'c Connection,
    config: &'s Config,
    bay: &'b mut dyn Bay,
    operation: Operation,
    device: String,
    /// `None` only between a cartridge leaving and the next arriving.
    here: Option<Presence<'c, 's>>,
    /// Volumes found bad for a slice (by its hash), and how much of the slice
    /// had been delivered when they were: a volume is asked again only once
    /// another has delivered past that.
    bad: HashMap<(i64, String), u64>,
    /// Volumes whose copy of a slice did not hash as written. Such a copy can
    /// never prove a delivered slice whole, which is all a slice already
    /// delivered in full is waiting for.
    hash_bad: std::collections::HashSet<(i64, String)>,
    /// The tape file the last attempt read on `here`, for a salvage pass.
    last_position: Option<u32>,
    /// Whether a stage set has no other copy anywhere, per cartridge.
    sole: HashMap<(i64, i64), bool>,
    /// What is being restored, for the prompt and the refusal.
    subject: String,
    /// File 0's head, read to identify the loaded volume, for the first
    /// contact check.
    primed: Option<Vec<u8>>,
    /// The restore's plan, `(stage set, slice, volume)` in slice order: what
    /// a prompt for the next cartridge says it holds (#478).
    route: Vec<(i64, i64, i64)>,
    /// Cartridges the operator was asked for and did not give (item 266):
    /// never asked for again in this restore.
    declined: std::collections::HashSet<i64>,
    pub(crate) substitutions: Vec<Substitution>,
    pub(crate) damage: Vec<Damage>,
}

impl<'c, 's, 'b> Supply<'c, 's, 'b> {
    /// A supply that starts on the cartridge the caller has opened a contact
    /// for.
    pub(crate) fn start(
        conn: &'c Connection,
        bay: &'b mut dyn Bay,
        guard: OpenContact<'c>,
        volume_id: Option<i64>,
        label: &str,
        site: ContactSite<'s>,
    ) -> Self {
        let operation = site.operation();
        let device = site.device().to_string();
        Supply {
            conn,
            config: site.config(),
            bay,
            operation,
            device,
            here: Some(Presence {
                volume_id,
                label: label.to_string(),
                guard: Some(guard),
                site: PresenceSite::Given(site),
                notes: Vec::new(),
            }),
            bad: HashMap::new(),
            hash_bad: std::collections::HashSet::new(),
            last_position: None,
            sole: HashMap::new(),
            subject: String::new(),
            primed: None,
            route: Vec::new(),
            declined: std::collections::HashSet::new(),
            substitutions: Vec::new(),
            damage: Vec::new(),
        }
    }

    /// Hand over File 0's head, when the loaded-tape path has read it.
    pub(crate) fn prime(&mut self, file0: Option<Vec<u8>>) {
        self.primed = file0;
    }

    /// The restore's first contact check, on the cartridge it started on
    /// ([`super::corroborate_at_contact`]): a wrong tape is refused before
    /// a scratch directory is made or a key loaded.
    pub(crate) fn corroborate_first(&mut self, label: &str) -> Result<()> {
        let serial = self.here.as_ref().and_then(|p| {
            p.site
                .with(self.config, self.operation, &self.device, |site| {
                    site.medium_serial().map(str::to_string)
                })
        });
        match self.primed.take() {
            Some(bytes) => {
                let mut peeked = crate::volume::loaded::Peeked::primed(self.bay.store(), bytes);
                super::corroborate_at_contact(self.conn, label, &mut peeked, serial.as_deref())
            }
            None => {
                super::corroborate_at_contact(self.conn, label, self.bay.store(), serial.as_deref())
            }
        }
    }

    /// Name what is being restored, for the prompt: `unit "photos" v2`.
    pub(crate) fn set_subject(&mut self, subject: impl Into<String>) {
        self.subject = subject.into();
    }

    /// The slices the restore reads, each with the volume it is read from:
    /// what the prompt for a version's next cartridge names (#478).
    pub(super) fn set_route(&mut self, positions: &[WritePositionInfo]) {
        self.route = positions
            .iter()
            .map(|wp| (wp.stage_set_id, wp.slice_number, wp.volume_id))
            .collect();
    }

    /// Whether a person can be asked to change the cartridge.
    pub(crate) fn attended(&self) -> bool {
        self.bay.attended()
    }

    /// No cartridge is in the drive: the operator stopped at a prompt that
    /// released it, or the one to go on with could not be had back. Nothing
    /// more can be read in this contact (review 15 B4a-1).
    pub(crate) fn nothing_loaded(&self) -> bool {
        self.here.is_none()
    }

    pub(crate) fn here_volume(&self) -> Option<i64> {
        self.here.as_ref().and_then(|p| p.volume_id)
    }

    pub(crate) fn here_label(&self) -> Option<String> {
        self.here.as_ref().map(|p| p.label.clone())
    }

    /// Record `note` against the cartridge in the drive.
    pub(crate) fn note_here(&mut self, note: String) {
        if let Some(p) = self.here.as_mut() {
            p.notes.push(note);
        }
    }

    /// Close the last cartridge's contact with the restore's outcome, and
    /// take its health reading.
    pub(crate) fn finish(mut self, outcome: Option<&TapectlError>) {
        if let Some(mut p) = self.here.take() {
            p.close(
                self.conn,
                self.config,
                self.operation,
                &self.device,
                outcome,
            );
        }
    }

    // ── reading a slice ───────────────────────────────────────────────

    /// Read slice `wp` into `sink`, from the cartridge in the drive or, if
    /// that cannot give it whole, from another that holds it, and as a last
    /// resort with holes for the chunks nobody can give. See the module doc.
    pub(super) fn read_slice(
        &mut self,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
        compression: Option<Algorithm>,
    ) -> Result<SliceRead> {
        let mut out = SliceOut::new(wp.slice_number, compression, wp.size_bytes.max(0) as u64);
        if let Err(why) = out.reserve(out.expected_bytes(wp.encrypted_bytes.max(0) as u64)) {
            return Ok(SliceRead {
                bad: Some(why),
                ..SliceRead::default()
            });
        }
        let fate = self.fill_slice(wp, identities, &mut out)?;
        let (unavailable, bad) = match fate {
            Fate::Read => (None, None),
            Fate::Unavailable(why) => (Some(why), None),
            Fate::Bad(why) => (None, Some(why)),
        };
        Ok(SliceRead {
            authentic_bytes: if bad.is_some() {
                0
            } else {
                out.delivered() - out.hole_bytes
            },
            bytes: if bad.is_some() { Vec::new() } else { out.bytes },
            holes: if bad.is_some() { Vec::new() } else { out.holes },
            unavailable,
            bad,
        })
    }

    /// Whether no other live volume holds any slice of `wp`'s stage set, so
    /// that a damaged slice has nowhere else to come from. Asked once per
    /// stage set and cartridge, with the catalog and never the tape.
    fn sole_copy(&mut self, wp: &WritePositionInfo) -> Result<bool> {
        let Some(volume) = self.here_volume() else {
            return Ok(true);
        };
        if let Some(&sole) = self.sole.get(&(wp.stage_set_id, volume)) {
            return Ok(sole);
        }
        let sole = !slice_holders::other_copies_exist(self.conn, wp.stage_set_id, volume)?;
        self.sole.insert((wp.stage_set_id, volume), sole);
        Ok(sole)
    }

    fn fill_slice(
        &mut self,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
        out: &mut SliceOut,
    ) -> Result<Fate> {
        let mut holders: Option<Vec<Holder>> = None;
        // The first cartridge it failed on and why: what a substitution, a
        // refusal or a hole is described by.
        let mut first: Option<(String, Defect)> = None;
        // The slice is delivered in full and nothing has shown it to be the
        // slice: where, and why. Only a copy that hashes as written can still
        // settle it.
        let mut unproven: Option<(String, String)> = None;
        let mut tried = false;
        // Where the slice was last read on the cartridge in the drive: this
        // slice's own reads only, so a slice never tried here is never
        // salvaged from the tape file of the one before it.
        self.last_position = None;
        // With no other copy anywhere there is nothing to wait for: one pass,
        // holes where the chunks do not authenticate.
        let sole = self.sole_copy(wp)?;
        loop {
            match self.choose(wp, out.delivered(), tried, unproven.is_some(), &mut holders)? {
                Choice::Here(position) => {
                    tried = true;
                    self.last_position = Some(position);
                    if sole {
                        break;
                    }
                    let attempt = self.attempt(position, wp, identities, out)?;
                    let why_unproven = match &attempt {
                        Attempt::Unproven(_, why) => Some(*why),
                        _ => None,
                    };
                    match attempt {
                        Attempt::Complete => {
                            if let Some((damaged_on, defect)) = &first {
                                self.supplied(wp, damaged_on, defect);
                            }
                            return Ok(Fate::Read);
                        }
                        Attempt::Stopped(defect) | Attempt::Unproven(defect, _) => {
                            let label = self.here_label().unwrap_or_default();
                            warn!(
                                slice = wp.slice_number,
                                volume = %label,
                                delivered = out.delivered(),
                                "{}",
                                defect.describe(wp)
                            );
                            progress::log(&format!("{label}: {}", defect.describe(wp)));
                            self.note_here(format!(
                                "slice {} damaged here ({})",
                                wp.slice_number,
                                short_cause(&defect)
                            ));
                            self.mark_bad(&wp.sha256_encrypted, out.delivered());
                            if matches!(defect, Defect::Hash { .. }) {
                                if let Some(volume) = self.here_volume() {
                                    self.hash_bad.insert((volume, wp.sha256_encrypted.clone()));
                                }
                            }
                            if let Some(why) = why_unproven {
                                unproven = Some((
                                    label.clone(),
                                    format!(
                                        "{label}: {}; every chunk authenticates, but {why}",
                                        defect.describe(wp)
                                    ),
                                ));
                            }
                            let substitutable = defect.substitutable();
                            first.get_or_insert((label, defect));
                            if !substitutable {
                                // Identical on every copy: another cartridge cannot help.
                                break;
                            }
                        }
                    }
                }
                Choice::Next(holder) => {
                    // Item 266, R7: a cartridge the restore is not given is
                    // not an error. Its slices are on another tape, not
                    // damaged (R6): the files in them are left out and
                    // listed, and the restore goes on with what it has.
                    if self.declined.contains(&holder.volume_id) {
                        return Ok(Fate::Unavailable(self.not_given(
                            wp,
                            &holder,
                            "was not loaded",
                        )));
                    }
                    if !self.bay.attended() {
                        return Ok(Fate::Unavailable(self.not_given(
                            wp,
                            &holder,
                            "cannot be loaded: tapectl swaps no cartridge without a person at \
                             the terminal, and --yes cannot load one",
                        )));
                    }
                    let (why, what) = self.why_next(wp, &holder);
                    self.note_here(format!(
                        "{} continues on {} at slice {}",
                        self.subject, holder.label, wp.slice_number
                    ));
                    match self.change_to(
                        holder.volume_id,
                        &holder.label,
                        holder.standing == Standing::Quarantined,
                        why,
                        &what,
                        Some("go on with what is held (I do not have it): its files are listed"),
                    )? {
                        Changed::Loaded => {}
                        Changed::Stopped(e) => return Err(e),
                        Changed::Declined => {
                            self.declined.insert(holder.volume_id);
                            return Ok(Fate::Unavailable(self.not_given(
                                wp,
                                &holder,
                                "was not loaded",
                            )));
                        }
                    }
                }
                Choice::Elsewhere(holder) => {
                    if !self.bay.attended() {
                        let list = holders.clone().unwrap_or_default();
                        return Err(self.refuse_unattended(wp, first.as_ref(), &list));
                    }
                    let why = self.why_wanted(wp, first.as_ref());
                    match self.change_to(
                        holder.volume_id,
                        &holder.label,
                        holder.standing == Standing::Quarantined,
                        why,
                        "an identical copy of it",
                        Some("leave a hole where the slice is damaged"),
                    )? {
                        Changed::Loaded => {}
                        Changed::Stopped(e) => return Err(e),
                        Changed::Declined => break,
                    }
                }
                Choice::Nowhere => break,
            }
        }
        if let Some((on, reason)) = unproven {
            // Already delivered in full: reading it again could only say the
            // same.
            self.record_damage(wp, on, reason, Vec::new());
            return Ok(Fate::Read);
        }
        Ok(match self.salvage(wp, identities, out, first)? {
            None => Fate::Read,
            Some(why) => {
                self.note_bad(wp, &why);
                Fate::Bad(why)
            }
        })
    }

    /// A slice nothing could read, as a whole: said, and put on the
    /// restore's account. The members in it are left out and listed by the
    /// reader, and the restore goes on (item 264).
    fn note_bad(&mut self, wp: &WritePositionInfo, why: &str) {
        warn!(
            slice = wp.slice_number,
            "{why}: the files in the slice are left out"
        );
        progress::log(&format!("slice {}: left out, {why}", wp.slice_number));
        self.note_here(format!("slice {} could not be read", wp.slice_number));
    }

    /// The words for a slice that is on a cartridge the restore was not
    /// given.
    fn not_given(&self, wp: &WritePositionInfo, holder: &Holder, why: &str) -> String {
        let shelf = slice_holders::shelf_of(self.conn, holder.volume_id, &holder.label);
        format!(
            "slice {} is on {} ({}), which {why}",
            wp.slice_number,
            holder.label,
            shelf.describe()
        )
    }

    /// Nothing can give the rest of the slice whole: read it from the
    /// cartridge in the drive with a hole recorded for every chunk that does
    /// not authenticate, and record the damage.
    ///
    /// The chunks that do authenticate are written, whatever the copy's
    /// checksum says: each is proven genuine by its own tag, and a hash can
    /// only say that something, somewhere, differs. A tag does not say which
    /// age file a chunk is of: chunks of another file than the one that
    /// began the slice are refused, and a slice every chunk of which
    /// authenticates under a checksum that does not match is whole only if
    /// its plaintext matches the checksum recorded for it. Holes, or no way
    /// to hash the plaintext, leave the slice unproven, and it is said so.
    fn salvage(
        &mut self,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
        out: &mut SliceOut,
        first: Option<(String, Defect)>,
    ) -> Result<Option<String>> {
        let Some(position) = self.last_position else {
            return Ok(Some(format!(
                "slice {} of {} is held by no cartridge the catalog knows of that has not \
                 already failed it",
                wp.slice_number, self.subject
            )));
        };
        let before_holes = out.holes.len();
        let mut raw = self.attempt_raw(position, wp, identities, out, Mode::Tolerant)?;
        // A drive that does not answer is not a bad slice: the next slice
        // would fail the same way, and each would be listed as damaged. The
        // restore ends here, as it did before slices could be left out.
        if let Some(Err(e)) = &raw.read {
            if device_failure(e) {
                return Err(TapectlError::Other(format!(
                    "slice {} of {} cannot be read, and the drive is not answering: {e}",
                    wp.slice_number, self.subject
                )));
            }
        }
        let label = self.here_label().unwrap_or_default();
        let hash_ok = raw.hash_ok;
        let here_defect = raw.defect();
        let described = |cause: &Option<(String, Defect)>| {
            cause
                .as_ref()
                .map(|(on, d)| format!("{on}: {}", d.describe(wp)))
        };
        let cause: Option<(String, Defect)> =
            first.or_else(|| here_defect.map(|d| (label.clone(), d)));
        let ended = match raw.ended {
            Ok(ended) => ended,
            // The sink failed (the pipe, the host): not the medium, and not
            // one slice's fault. Said as `attempt` says it.
            Err(sink) => {
                return Err(match described(&cause) {
                    Some(d) => TapectlError::Other(format!("{d}; {sink}")),
                    None => sink,
                });
            }
        };
        // The age file is longer than the slice can be: nothing of the tolerant
        // read is kept, and the slice is bad by name (#594 4-7).
        if let Some(why) = out.overrun.take() {
            return Ok(Some(format!(
                "{}; {why}",
                described(&cause)
                    .unwrap_or_else(|| format!("slice {} cannot be read", wp.slice_number)),
            )));
        }
        if let Some(e) = ended.open_error {
            let text = format!(
                "{}; and it cannot be read around: {e}",
                described(&cause)
                    .unwrap_or_else(|| format!("slice {} cannot be read", wp.slice_number)),
            );
            // The evidence says whose fault it is, as `attempt` reads it: a
            // checksum that does not match, or a failed read, is the medium's
            // and the slice is bad (item 264). A header that will not open
            // under a ciphertext that hashes as written is the keys, or a
            // file that is not age: every slice would say so, and the
            // restore is refused here, at the first one.
            return if cause.is_some() {
                Ok(Some(text))
            } else {
                Err(TapectlError::Other(text))
            };
        }
        if ended.other_file {
            // The cartridge in the drive is not the file the slice was begun
            // from. One that hashes as recorded is the slice, and the part
            // that came from elsewhere is dropped for it.
            if hash_ok {
                out.reset();
                return self.salvage(wp, identities, out, cause);
            }
            return Ok(Some(
                self.other_file_error(wp, hash_ok, described(&cause))
                    .to_string(),
            ));
        }
        let new_holes: Vec<Range<u64>> = out.holes[before_holes..].to_vec();
        if new_holes.is_empty() {
            // Every chunk authenticated after all: chunks other cartridges
            // gave, and this one's own. A copy that hashes as written is the
            // slice; one that does not is the slice only if its plaintext
            // says so.
            let proof = if hash_ok {
                Proof::Whole
            } else {
                prove_plaintext(wp, out)?
            };
            match proof {
                Proof::Whole => {
                    if let Some((on, d)) = &cause {
                        self.supplied(wp, on, d);
                    }
                    return Ok(None);
                }
                Proof::Wrong => {
                    // Authentic bytes that are not this slice are no use to
                    // the reader: the slice is a hole from end to end.
                    let len = out.delivered();
                    out.reset();
                    out.hole(len);
                    let reason = format!(
                        "{}; every chunk authenticates, but the plaintext does not match the \
                         checksum recorded for the slice — it is not the slice the catalog \
                         expects",
                        described(&cause).unwrap_or_else(|| format!("slice {}", wp.slice_number)),
                    );
                    self.record_damage(wp, label, reason, out.holes.clone());
                    return Ok(None);
                }
                Proof::Unproven(why) => {
                    let reason = format!(
                        "{}; every chunk authenticates, but {why}",
                        described(&cause).unwrap_or_else(|| format!("slice {}", wp.slice_number)),
                    );
                    self.record_damage(wp, label, reason, Vec::new());
                    return Ok(None);
                }
            }
        }
        let reason = described(&cause).unwrap_or_else(|| Defect::Chunk.describe(wp));
        let lost: u64 = new_holes.iter().map(|h| h.end - h.start).sum();
        warn!(
            slice = wp.slice_number,
            volume = %label,
            holes = new_holes.len(),
            bytes = lost,
            "no cartridge can give this slice whole: its damaged chunks are recorded as holes"
        );
        progress::log(&format!(
            "slice {}: {} hole(s), {lost} byte(s) where no copy authenticates",
            wp.slice_number,
            new_holes.len()
        ));
        self.record_damage(wp, label, reason, new_holes);
        Ok(None)
    }

    /// Put a slice that could not be proven whole on the restore's account.
    fn record_damage(
        &mut self,
        wp: &WritePositionInfo,
        volume: String,
        reason: String,
        holes: Vec<Range<u64>>,
    ) {
        if holes.is_empty() {
            warn!(
                slice = wp.slice_number,
                volume = %volume,
                "{reason}: the slice is unproven, and the files in it are checked one by one"
            );
            progress::log(&format!("slice {}: unproven — {reason}", wp.slice_number));
            self.note_here(format!("slice {} unproven", wp.slice_number));
        } else {
            self.note_here(format!(
                "slice {} written with {} hole(s)",
                wp.slice_number,
                holes.len()
            ));
        }
        self.damage.push(Damage {
            slice_number: wp.slice_number,
            volume,
            reason,
            holes,
        });
    }

    /// A slice was completed by a cartridge other than the one it first
    /// failed on.
    fn supplied(&mut self, wp: &WritePositionInfo, damaged_on: &str, defect: &Defect) {
        let supplier = self.here_label().unwrap_or_default();
        if supplier == damaged_on {
            // Whole from the one cartridge: nothing was substituted.
            return;
        }
        info!(
            slice = wp.slice_number,
            from = %supplier,
            damaged_on = %damaged_on,
            "slice read from another copy"
        );
        progress::log(&format!(
            "slice {} of {} read from {supplier}, a copy of the one damaged on {damaged_on}",
            wp.slice_number, self.subject
        ));
        self.note_here(format!(
            "supplied slice {} of {} for {damaged_on}",
            wp.slice_number, self.subject
        ));
        self.substitutions.push(Substitution {
            slice_number: wp.slice_number,
            supplied_by: supplier,
            damaged_on: damaged_on.to_string(),
            reason: short_cause(defect),
        });
    }

    fn mark_bad(&mut self, sha: &str, delivered: u64) {
        if let Some(volume) = self.here_volume() {
            self.bad.insert((volume, sha.to_string()), delivered);
        }
    }

    /// Where the next read of `wp` comes from.
    fn choose(
        &mut self,
        wp: &WritePositionInfo,
        delivered: u64,
        tried: bool,
        awaiting_proof: bool,
        holders: &mut Option<Vec<Holder>>,
    ) -> Result<Choice> {
        let sha = &wp.sha256_encrypted;
        // A volume is usable for a slice until it failed it, and again once
        // another has delivered past where it failed. A slice already
        // delivered in full awaits only a copy that hashes as written, which
        // a volume that did not hash cannot be.
        let hash_bad = &self.hash_bad;
        let usable = |bad: &HashMap<(i64, String), u64>, volume: i64| {
            bad.get(&(volume, sha.clone()))
                .is_none_or(|&at| delivered > at)
                && !(awaiting_proof && hash_bad.contains(&(volume, sha.clone())))
        };
        let parse = |position: &str| -> Result<u32> {
            position.parse().map_err(|_| {
                TapectlError::Other(format!(
                    "slice {} has no tape position the catalog can read (\"{position}\")",
                    wp.slice_number
                ))
            })
        };
        // Nothing in the drive (released for a prompt that was answered
        // "stop"): no read can be made, and none is tried (review 15 B4a-1).
        if self.here.is_none() {
            return Err(TapectlError::Other(format!(
                "restore of {} stopped: no cartridge is in the drive to read slice {} from",
                self.subject, wp.slice_number
            )));
        }
        let Some(here) = self.here_volume() else {
            // A cartridge the catalog has no row for: the slice's own
            // position, once, and nothing to substitute from.
            return Ok(if tried {
                Choice::Nowhere
            } else {
                Choice::Here(parse(&wp.position)?)
            });
        };
        // The cartridge in the drive is the one this position is for: no
        // question for the catalog (a clean restore asks none).
        if here == wp.volume_id && usable(&self.bad, here) {
            return Ok(Choice::Here(parse(&wp.position)?));
        }
        if holders.is_none() {
            *holders = Some(slice_holders::holders_of(self.conn, sha)?);
        }
        let all = holders.as_ref().expect("just loaded");
        if let Some(h) = all.iter().find(|h| h.volume_id == here) {
            if usable(&self.bad, here) {
                return Ok(Choice::Here(h.position));
            }
        }
        // The cartridge the plan reads this slice from (#478): asked for
        // before any other holder, as the next one when nothing has failed.
        if wp.volume_id != here {
            if let Some(h) = all
                .iter()
                .find(|h| h.volume_id == wp.volume_id && usable(&self.bad, h.volume_id))
            {
                return Ok(if tried {
                    Choice::Elsewhere(h.clone())
                } else {
                    Choice::Next(h.clone())
                });
            }
        }
        Ok(
            match all
                .iter()
                .find(|h| h.volume_id != here && usable(&self.bad, h.volume_id))
            {
                Some(h) => Choice::Elsewhere(h.clone()),
                None => Choice::Nowhere,
            },
        )
    }

    /// Why the next cartridge of the plan is being asked for, and what it
    /// holds, for the prompt (#478): the run of slices the plan reads from
    /// it, by the restore's route.
    fn why_next(&self, wp: &WritePositionInfo, holder: &Holder) -> (String, String) {
        let run: Vec<i64> = self
            .route
            .iter()
            .filter(|(set, _, volume)| *set == wp.stage_set_id && *volume == holder.volume_id)
            .map(|(_, slice, _)| *slice)
            .skip_while(|slice| *slice < wp.slice_number)
            .scan(wp.slice_number - 1, |last, slice| {
                (slice == *last + 1).then(|| {
                    *last = slice;
                    slice
                })
            })
            .collect();
        let last = run.last().copied().unwrap_or(wp.slice_number);
        let slices = super::span::slices_phrase(wp.slice_number, last);
        let here = self
            .here_label()
            .unwrap_or_else(|| "the cartridge in the drive".into());
        let mut volumes: Vec<i64> = self
            .route
            .iter()
            .filter(|(set, _, _)| *set == wp.stage_set_id)
            .map(|(_, _, volume)| *volume)
            .collect();
        volumes.dedup();
        let why = if volumes.len() > 1 {
            format!(
                "{} is held across cartridges and read in slice order \
                 (volume-format-v3.md §5.3): slice {} is next, and it is not on {here}.",
                capitalised(&self.subject),
                wp.slice_number,
            )
        } else {
            format!(
                "Slice {} of {} is next, and it is not on {here}.",
                wp.slice_number, self.subject
            )
        };
        (why, format!("{slices} of {}", self.subject))
    }

    /// Why a cartridge is being asked for, for the prompt.
    fn why_wanted(&self, wp: &WritePositionInfo, first: Option<&(String, Defect)>) -> String {
        match first {
            Some((on, d)) => format!(
                "Slice {} of {} is damaged on {on}: {}.",
                wp.slice_number,
                self.subject,
                d.describe(wp)
            ),
            None => format!(
                "Slice {} of {} is not held by {}.",
                wp.slice_number,
                self.subject,
                self.here_label().unwrap_or_else(|| "this cartridge".into())
            ),
        }
    }

    /// The refusal when another cartridge could give the slice and nobody is
    /// at the terminal to load it.
    fn refuse_unattended(
        &self,
        wp: &WritePositionInfo,
        first: Option<&(String, Defect)>,
        holders: &[Holder],
    ) -> TapectlError {
        let on = self.here_label().unwrap_or_else(|| "the cartridge".into());
        let cause = match first {
            Some((_, d)) => d.describe(wp),
            None => format!("slice {} is not on {on}", wp.slice_number),
        };
        let others: Vec<&Holder> = holders
            .iter()
            .filter(|h| Some(h.volume_id) != self.here_volume())
            .collect();
        let holding: Vec<String> = others
            .iter()
            .map(|h| {
                let shelf = slice_holders::shelf_of(self.conn, h.volume_id, &h.label);
                format!(
                    "{} ({}{})",
                    h.label,
                    shelf.describe(),
                    if h.standing == Standing::Quarantined {
                        "; quarantined, a last resort"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let first_label = others.first().map(|h| h.label.as_str()).unwrap_or_default();
        TapectlError::Other(format!(
            "slice {} of {} cannot be read from {on} ({cause}), and an identical copy of it is \
             held by {}. tapectl swaps no cartridge without a person at the terminal, and \
             --yes cannot load one: run it from a terminal and it will ask for that cartridge, \
             or restore from it directly (--from {first_label}). Nothing further was written; \
             what was restored before this slice stays where it is",
            wp.slice_number,
            self.subject,
            holding.join(", "),
        ))
    }

    // ── one attempt ───────────────────────────────────────────────────

    /// One strict read of `wp` from the cartridge in the drive, at tape file
    /// `position`, delivering what `out` still lacks.
    fn attempt(
        &mut self,
        position: u32,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
        out: &mut SliceOut,
    ) -> Result<Attempt> {
        let delivered_before = out.delivered();
        let mut raw = self.attempt_raw(position, wp, identities, out, Mode::Strict)?;
        // The cause, by the evidence there is: the tape would not read; what
        // it gave does not hash; it hashes and a chunk is bad anyway.
        let hash_ok = raw.hash_ok;
        let defect = raw.defect();
        let ended = match raw.ended {
            Ok(ended) => ended,
            // The sink failed (the disk): not the medium.
            Err(sink) => {
                return Err(match defect {
                    Some(d) => TapectlError::Other(format!("{}; {sink}", d.describe(wp))),
                    None => sink,
                })
            }
        };
        if let Some(e) = ended.open_error {
            return match defect {
                Some(d) => Ok(Attempt::Stopped(d)),
                // The hash matched, so this is not the medium: the keys, or a
                // file that is not age.
                None => Err(e),
            };
        }
        if ended.other_file {
            if hash_ok {
                // This copy hashes as the catalog recorded: it IS the slice,
                // and the file the part already read came from is not.
                // Drop that part and read this copy afresh.
                out.reset();
                return self.attempt(position, wp, identities, out);
            }
            return Ok(Attempt::Stopped(Defect::OtherFile));
        }
        if ended.stopped {
            return Ok(Attempt::Stopped(defect.unwrap_or(Defect::Chunk)));
        }
        // Every chunk the sink lacked authenticated. A ciphertext that
        // hashes as written is the slice, and the part an earlier read gave
        // is that same file (the header was checked), so it is whole.
        if hash_ok {
            return Ok(Attempt::Complete);
        }
        let Some(defect) = defect else {
            return Ok(Attempt::Complete);
        };
        // It does not hash, and a chunk's tag says nothing of WHICH age file
        // this is: only the plaintext, against the checksum recorded for the
        // slice, can say the bytes written are the slice.
        match prove_plaintext(wp, out)? {
            Proof::Whole => {
                // The copy's bad bytes lay in what another copy had already
                // given (or in the header's unauthenticated margin): the
                // plaintext is whole, and shown to be.
                info!(
                    slice = wp.slice_number,
                    delivered_before,
                    "{} — every chunk still needed authenticated and the plaintext matches the \
                     recorded checksum, so the slice is whole",
                    defect.describe(wp)
                );
                Ok(Attempt::Complete)
            }
            Proof::Wrong => {
                warn!(
                    slice = wp.slice_number,
                    "{} — every chunk authenticates but the plaintext is not the slice the \
                     catalog recorded",
                    defect.describe(wp)
                );
                // A slice that is not the slice is not kept: another copy is
                // read afresh.
                out.reset();
                Ok(Attempt::Stopped(defect))
            }
            Proof::Unproven(why) => {
                info!(
                    slice = wp.slice_number,
                    "{} — every chunk authenticates but {why}",
                    defect.describe(wp)
                );
                Ok(Attempt::Unproven(defect, why))
            }
        }
    }

    /// The refusal when the cartridge in the drive holds another age file
    /// than the one that began the slice. `matches_catalog`: this copy's own
    /// checksum is the recorded one, so it is the slice and the part already
    /// read is not.
    fn other_file_error(
        &self,
        wp: &WritePositionInfo,
        matches_catalog: bool,
        cause: Option<String>,
    ) -> TapectlError {
        let verdict = if matches_catalog {
            "this copy's checksum matches the catalog, so the part already read is not the slice"
        } else {
            "neither can be shown to be the slice"
        };
        TapectlError::Other(format!(
            "slice {} of {} cannot be completed: the cartridge in the drive holds a different \
             age file for it (another header and nonce) from the part already read, and chunks \
             of two files are never mixed — {verdict}{}",
            wp.slice_number,
            self.subject,
            cause.map(|d| format!(" ({d})")).unwrap_or_default(),
        ))
    }

    fn attempt_raw(
        &mut self,
        position: u32,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
        out: &mut SliceOut,
        mode: Mode,
    ) -> Result<Raw> {
        out.begin_attempt();
        let (pipe_reader, pipe_writer) = std::io::pipe()?;
        let encrypted = wp.encrypted_bytes.max(0) as u64;
        let store = self.bay.store();
        let out_ref = &mut *out;
        let (read, actual_hash, ended) = std::thread::scope(|s| {
            let decrypt =
                s.spawn(move || decrypt_chunks(pipe_reader, identities, encrypted, mode, out_ref));
            let mut bounded =
                TruncatingWriter::new(HashingWriter::new(Detachable::new(pipe_writer)), encrypted);
            let read = store.read_file(position, &mut progress::CountingWriter(&mut bounded));
            let hashing = bounded.into_inner();
            let actual_hash = hashing.finalize_hex();
            // Closes the pipe: the decrypt thread sees the end of the slice.
            drop(hashing);
            (read, actual_hash, decrypt.join())
        });
        let ended = ended.map_err(|_| {
            TapectlError::Other(format!(
                "slice {}: the decrypt thread panicked",
                wp.slice_number
            ))
        })?;
        Ok(Raw {
            hash_ok: actual_hash == wp.sha256_encrypted,
            actual_hash,
            read: Some(read),
            ended,
        })
    }

    // ── changing the cartridge ───────────────────────────────────────

    /// Make sure the cartridge `label` is in the drive, asking for it if it
    /// is not (the fill of item 102 reads whole stage sets off it).
    pub(crate) fn ensure_loaded(
        &mut self,
        volume_id: i64,
        label: &str,
        quarantined: bool,
        why: String,
        what: &str,
        skip_means: Option<&'static str>,
    ) -> Result<Changed> {
        if self.here_volume() == Some(volume_id) {
            return Ok(Changed::Loaded);
        }
        self.change_to(volume_id, label, quarantined, why, what, skip_means)
    }

    /// Ask for `label`'s cartridge: close the one in the drive (its contact,
    /// its health reading), release the device, ask, and on "loaded" open
    /// the drive on what is there and check it is the cartridge asked for.
    /// With no `skip_means` there is no going on without it: a "skip" stops,
    /// as "stop" does. A stop is [`Changed::Stopped`], with the error the
    /// restore ends with, so a caller can tell it from a swap that failed.
    fn change_to(
        &mut self,
        volume_id: i64,
        label: &str,
        quarantined: bool,
        why: String,
        what: &str,
        skip_means: Option<&'static str>,
    ) -> Result<Changed> {
        let previous = self.here.as_ref().map(|p| (p.volume_id, p.label.clone()));
        let saved_position = self.last_position;
        self.leave();
        let shelf = slice_holders::shelf_of(self.conn, volume_id, label);
        let want = Want {
            why,
            holds: holds_line(label, &shelf, what, quarantined),
            label: label.to_string(),
            device: self.device.clone(),
            skip_means,
        };
        loop {
            match self.bay.ask(&want) {
                Answer::Loaded => match self.arrive(Some(volume_id), label) {
                    Ok(()) => return Ok(Changed::Loaded),
                    Err(e) => {
                        // Not the cartridge asked for (or one this drive
                        // cannot read): say so, and ask again.
                        progress::stderr_println(&format!("{e}"));
                        self.bay.release();
                    }
                },
                Answer::Skip if skip_means.is_some() => {
                    let Some((pv, pl)) = previous else {
                        return Err(TapectlError::Other(format!(
                            "restore of {} stopped: no cartridge to go on with",
                            self.subject
                        )));
                    };
                    self.return_to(pv, &pl)?;
                    self.last_position = saved_position;
                    return Ok(Changed::Declined);
                }
                Answer::Stop | Answer::Skip => {
                    return Ok(Changed::Stopped(TapectlError::Other(format!(
                        "restore of {} stopped at the operator's request while waiting for \
                         {label}. What was restored before this point stays where it is",
                        self.subject
                    ))))
                }
            }
        }
    }

    /// Go on without the cartridge asked for: the one that was in the drive
    /// is opened again. If something else is in it by now (a cartridge that
    /// was tried and refused), it is asked for back.
    fn return_to(&mut self, volume_id: Option<i64>, label: &str) -> Result<()> {
        loop {
            let e = match self.arrive(volume_id, label) {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            progress::stderr_println(&format!("{e}"));
            self.bay.release();
            let shelf = volume_id
                .map(|id| slice_holders::shelf_of(self.conn, id, label))
                .unwrap_or_default();
            let want = Want {
                why: format!("To go on, {label} has to be back in the drive."),
                holds: format!("{label} is {}.", shelf.describe()),
                label: label.to_string(),
                device: self.device.clone(),
                skip_means: Some("give up (there is nothing else to go on with)"),
            };
            if self.bay.ask(&want) != Answer::Loaded {
                return Err(e);
            }
        }
    }

    /// The cartridge in the drive leaves: its contact closes `ok` with what
    /// it supplied, its health is read, and the device is released.
    fn leave(&mut self) {
        if let Some(mut p) = self.here.take() {
            p.close(self.conn, self.config, self.operation, &self.device, None);
        }
        self.bay.release();
        self.last_position = None;
    }

    /// A cartridge has been loaded: open the drive on it, open its contact,
    /// and check it is `label` ([`super::corroborate_at_contact`]: File 0's
    /// label and uuid, the chip serial against the cartridge bound to the
    /// volume, and #476's `requires`). A cartridge that fails is closed
    /// `failed` and the drive released.
    fn arrive(&mut self, volume_id: Option<i64>, label: &str) -> Result<()> {
        let arrival = self.bay.load(self.conn, self.config)?;
        let (guard, serial) =
            arrival.with_site(self.config, self.operation, &self.device, |site| {
                (
                    site.open_contact(self.conn, volume_id),
                    site.medium_serial().map(str::to_string),
                )
            });
        let identified =
            super::corroborate_at_contact(self.conn, label, self.bay.store(), serial.as_deref());
        let mut presence = Presence {
            volume_id,
            label: label.to_string(),
            guard: Some(guard),
            site: PresenceSite::Arrived(Box::new(arrival)),
            notes: Vec::new(),
        };
        match identified {
            Ok(()) => {
                self.here = Some(presence);
                self.last_position = None;
                Ok(())
            }
            Err(e) => {
                presence.close(
                    self.conn,
                    self.config,
                    self.operation,
                    &self.device,
                    Some(&e),
                );
                self.bay.release();
                Err(e)
            }
        }
    }
}

/// What one attempt measured, unclassified.
struct Raw {
    /// The tape read's result, until [`Raw::defect`] takes it.
    read: Option<Result<u64>>,
    hash_ok: bool,
    actual_hash: String,
    /// What the decrypt thread ended on, or the sink failing under it.
    ended: Result<Ended>,
}

impl Raw {
    /// The medium-side cause, by the evidence: the tape would not read, or
    /// what it gave does not hash. `None` when both are fine.
    fn defect(&mut self) -> Option<Defect> {
        match self.read.take() {
            Some(Err(e)) => Some(Defect::Read(e)),
            _ if !self.hash_ok => Some(Defect::Hash {
                actual: self.actual_hash.clone(),
            }),
            _ => None,
        }
    }
}

/// Whether a failed tape read says the drive is gone, not that the medium
/// is bad: the kernel's ENXIO (6), EBADF (9), ENODEV (19) and ENOMEDIUM
/// (123), or no cartridge loaded. `TapeDevice` reports a failed read as
/// `TapeIo("read: <strerror> (os error N)")`, so the number is read from
/// that text; EIO (5), a read error on the medium, and anything else are
/// not classed here, and stay a bad slice.
fn device_failure(e: &TapectlError) -> bool {
    match e {
        TapectlError::NoCartridgeLoaded { .. } => true,
        TapectlError::TapeIo(text) if text.starts_with("read: ") => [6, 9, 19, 123]
            .iter()
            .any(|n| text.ends_with(&format!("(os error {n})"))),
        _ => false,
    }
}

/// `subject` with its first letter capitalised, to open a sentence.
fn capitalised(subject: &str) -> String {
    let mut chars = subject.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn short_cause(defect: &Defect) -> String {
    match defect {
        Defect::Read(e) => format!("would not read: {e}"),
        Defect::Hash { .. } => "checksum mismatch".to_string(),
        Defect::Chunk => "a chunk failed authentication under a matching checksum".to_string(),
        Defect::OtherFile => "a different age file than the part already read".to_string(),
    }
}

/// The decrypt thread of one attempt: ciphertext from `src`, authenticated
/// chunk by chunk, to `out` from where `out` left off.
///
/// A file that will not open as age is not an error here — it is reported in
/// [`Ended`], because whether it is the medium's fault depends on the hash
/// the caller computes.
fn decrypt_chunks(
    src: std::io::PipeReader,
    identities: &[AnyIdentity],
    encrypted: u64,
    mode: Mode,
    out: &mut SliceOut,
) -> Result<Ended> {
    let mut chunks = match chunks::open(src, identities, encrypted) {
        Ok(chunks) => chunks,
        Err(e) => {
            return Ok(Ended {
                stopped: false,
                other_file: false,
                open_error: Some(e),
            })
        }
    };
    // One slice is one age file. A read whose file is not the one that
    // delivered the first bytes adds nothing: its chunks authenticate under
    // its own key, and prove nothing about the part already kept.
    let header = chunks.header().to_vec();
    if out.bound.as_deref().is_some_and(|bound| bound != header) {
        return Ok(Ended {
            stopped: false,
            other_file: true,
            open_error: None,
        });
    }
    let mut stopped = false;
    let skip = out.delivered();
    let mut pos = 0u64;
    let mut buf = Zeroizing::new(Vec::with_capacity(chunks::CHUNK));
    loop {
        let next = chunks
            .next(&mut buf)
            .map_err(|e| TapectlError::TapeIo(format!("slice {}: {e}", out.slice_number)))?;
        match next {
            Next::End => break,
            Next::Authentic => {
                let end = pos + buf.len() as u64;
                if end > skip {
                    let from = skip.saturating_sub(pos) as usize;
                    out.bind(&header);
                    out.write(&buf[from..]);
                }
                pos = end;
            }
            Next::Damaged { plain_len } => {
                let end = pos + plain_len as u64;
                if end > skip {
                    if mode == Mode::Strict {
                        stopped = true;
                        break;
                    }
                    out.bind(&header);
                    if let Err(why) = out.try_hole(end - skip.max(pos)) {
                        out.overrun = Some(why);
                        break;
                    }
                }
                pos = end;
            }
        }
    }
    Ok(Ended {
        stopped,
        other_file: false,
        open_error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::contact::Medium;

    /// Q85: an unrecognised answer asks again; the recognised ones keep their meaning.
    #[test]
    fn an_unrecognised_cartridge_answer_asks_again() {
        let said = |line: &str| format!("{:?}", parse_answer(line));
        for typo in ["skpi", "loaded.", "n", "x", "no way"] {
            assert_eq!(said(typo), "None", "{typo:?}");
        }
        for loaded in ["", "\n", " y ", "YES", "ok", "loaded", "done"] {
            assert_eq!(said(loaded), "Some(Loaded)", "{loaded:?}");
        }
        assert_eq!(said("skip"), "Some(Skip)");
        assert_eq!(said("S"), "Some(Skip)");
        for stop in ["stop", "Stop\n", "quit", "q"] {
            assert_eq!(said(stop), "Some(Stop)", "{stop:?}");
        }
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        sha2::Sha256::digest(bytes).into()
    }

    /// C1: which failed reads say the drive is gone. EIO is the medium's.
    #[test]
    fn a_failed_read_is_the_drives_only_when_the_device_is_gone() {
        let read = |text: &str| TapectlError::TapeIo(format!("read: {text}"));
        for gone in [
            "No such device (os error 19)",
            "No medium found (os error 123)",
            "No such device or address (os error 6)",
        ] {
            assert!(device_failure(&read(gone)), "{gone}");
        }
        assert!(device_failure(&TapectlError::NoCartridgeLoaded {
            device: "/dev/nst0".into()
        }));
        assert!(!device_failure(&read("Input/output error (os error 5)")));
        assert!(!device_failure(&TapectlError::TapeIo(
            "sink write: No such device (os error 19)".into()
        )));
    }

    /// The clean path hashes no plaintext of its own accord (the ciphertext
    /// hash is its proof); when the plaintext is wanted it is hashed from
    /// what was delivered, holes included as zeros.
    #[test]
    fn the_plaintext_digest_is_of_what_was_delivered() {
        let mut out = SliceOut::new(1, None, 0);
        out.begin_attempt();
        out.write(b"the first half, ");
        out.write(b"and the second");
        assert_eq!(
            out.plain_digest(),
            Some(digest(b"the first half, and the second"))
        );
    }

    /// A compressed slice's proof is of the decoded cut, never of the frame;
    /// a frame that does not decode to a whole cut of the recorded size has
    /// no digest.
    #[test]
    fn a_compressed_slices_digest_is_of_its_decoded_cut() {
        use crate::staging::pack::{Packer, Packing};
        let cut: Vec<u8> = (0..50_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let algorithm = Algorithm::Zstd;
        let mut packer = Packer::new(
            Packing {
                algorithm,
                level: algorithm.default_level(),
            },
            Vec::new(),
        )
        .unwrap();
        std::io::Write::write_all(&mut packer, &cut).unwrap();
        let frame = packer.finish().unwrap().0;
        let mut out = SliceOut::new(1, Some(algorithm), cut.len() as u64);
        out.write(&frame);
        assert_eq!(out.plain_digest(), Some(digest(&cut)));
        let mut short = SliceOut::new(1, Some(algorithm), cut.len() as u64);
        short.write(&frame[..frame.len() / 2]);
        assert_eq!(short.plain_digest(), None, "half a frame is no cut");
        let mut wrong_size = SliceOut::new(1, Some(algorithm), cut.len() as u64 + 1);
        wrong_size.write(&frame);
        assert_eq!(wrong_size.plain_digest(), None, "not the recorded size");
    }

    /// A slice that is not the slice is started over: nothing of it
    /// survives, not the bytes, the holes, or the file it was tied to.
    #[test]
    fn a_reset_forgets_everything_a_slice_was() {
        let mut out = SliceOut::new(1, None, 0);
        out.begin_attempt();
        out.bind(b"header-and-nonce");
        out.write(b"abc");
        out.hole(5);
        assert_eq!((out.delivered(), out.holes.len()), (8, 1));
        assert_eq!(
            out.bytes, b"abc\0\0\0\0\0",
            "a hole holds placeholders only"
        );
        out.reset();
        assert_eq!(
            (out.delivered(), out.holes.len(), out.hole_bytes),
            (0, 0, 0)
        );
        assert!(out.bound.is_none(), "free to be tied to another file");
        out.write(b"xy");
        assert_eq!(out.bytes, b"xy");
    }

    /// #571: the plaintext's buffer is made once, at the size the catalog
    /// gives, and an uncompressed slice's is its cut.
    #[test]
    fn the_plaintext_buffer_is_reserved_exactly_once_from_the_catalog() {
        let mut out = SliceOut::new(1, None, 3 * 1024 * 1024);
        assert_eq!(
            out.expected_bytes(999),
            3 * 1024 * 1024,
            "the cut, not the cipher"
        );
        out.reserve(out.expected_bytes(0)).unwrap();
        assert_eq!(out.bytes.capacity(), 3 * 1024 * 1024);
        out.write(&[7u8; 4096]);
        assert_eq!(
            out.bytes.capacity(),
            3 * 1024 * 1024,
            "a write grows nothing"
        );
        // What is kept across an attempt is not reserved twice.
        out.reserve(3 * 1024 * 1024).unwrap();
        assert_eq!(out.bytes.capacity(), 3 * 1024 * 1024);
    }

    /// #571: a compressed slice's frame is not recorded; it is the encrypted
    /// size less one 16-byte tag per 64 KiB chunk, which is the plaintext
    /// plus only the age header and nonce.
    #[test]
    fn a_frames_size_is_the_encrypted_size_less_the_tags() {
        let out = SliceOut::new(1, Some(Algorithm::Zstd), 123);
        let chunks = 5u64;
        let plain = 4 * chunks::CHUNK as u64 + 1000;
        let header = 200u64;
        let encrypted = header + plain + 16 * chunks;
        let expected = out.expected_bytes(encrypted);
        assert!(expected >= plain, "never below the frame: {expected}");
        assert_eq!(
            expected - plain,
            header,
            "over by the header and nonce only"
        );
        assert_eq!(out.expected_bytes(0), 0);
    }

    /// #571: a size no host can hold is an `Err` that says why, never an abort.
    #[test]
    fn a_plaintext_size_that_cannot_be_allocated_is_an_error_not_an_abort() {
        let mut out = SliceOut::new(1, None, u64::MAX / 2);
        let why = out.reserve(out.expected_bytes(0)).unwrap_err();
        assert!(why.contains("cannot be held in memory"), "{why}");
        let mut out = SliceOut::new(1, Some(Algorithm::Zstd), 1);
        assert!(out.reserve(u64::MAX / 2).is_err());
        assert!(out.bytes.is_empty());
    }

    /// A slice is tied to the age file that delivered its first bytes, and to
    /// that one only.
    #[test]
    fn a_slice_is_tied_to_the_first_file_that_wrote_to_it() {
        let mut out = SliceOut::new(1, None, 0);
        out.bind(b"first");
        out.bind(b"second");
        assert_eq!(out.bound.as_deref(), Some(&b"first"[..]));
    }

    fn damage(holes: Vec<Range<u64>>) -> Damage {
        Damage {
            slice_number: 7,
            volume: "L6-0001".into(),
            reason: "why".into(),
            holes,
        }
    }

    /// Both kinds of damage say the slice is unproven; only one has holes.
    #[test]
    fn damage_says_unproven_with_holes_or_without() {
        let holed = damage(vec![0..65536, 131072..131073]).describe();
        assert!(holed.contains("slice 7 on L6-0001"), "{holed}");
        assert!(holed.contains("2 hole(s), 65537 byte(s)"), "{holed}");
        assert!(holed.contains("0..65536, 131072..131073"), "{holed}");
        assert!(holed.contains("unproven"), "{holed}");
        let bare = damage(Vec::new()).describe();
        assert!(bare.contains("slice 7 on L6-0001"), "{bare}");
        assert!(
            bare.contains("unproven") && !bare.contains("hole"),
            "{bare}"
        );
    }

    // ── R18 (ADR-0012 item 343) ─────────────────────────────────────────

    use crate::tape::log_pages::tests::FixtureSource;
    use rusqlite::params;

    const DEVICE: &str = "/nonexistent/tapectl-supply-nst";

    fn config() -> Config {
        let mut config = Config::default();
        config.backends.lto.push(LtoBackendConfig {
            name: "supply-drive".to_string(),
            device_tape: DEVICE.to_string(),
            device_sg: "/nonexistent/tapectl-supply-sg".to_string(),
            generation: "LTO-8".to_string(),
            capacity_override: None,
            fill_ceiling: 0.95,
            enospc_buffer: "1GiB".to_string(),
            post_warning_bytes: None,
        });
        config
    }

    fn volume(conn: &Connection, label: &str) -> i64 {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'supply-drive', 'LTO-8', 12000000000000, 'active')",
            params![label],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// A cartridge's stay, its contact opened the way an arrival opens one
    /// (the sweep a phase, the open inside the restore's own).
    fn presence<'c, 'a>(
        conn: &'c Connection,
        site: ContactSite<'a>,
        volume_id: i64,
        label: &str,
        notes: &[&str],
    ) -> Presence<'c, 'a> {
        Presence {
            volume_id: Some(volume_id),
            label: label.to_string(),
            guard: Some(site.open_contact(conn, Some(volume_id))),
            site: PresenceSite::Given(site),
            notes: notes.iter().map(|n| n.to_string()).collect(),
        }
    }

    /// R18 (ADR-0012 item 343). Each cartridge in the drive during a restore
    /// (issue #480) is its own contact: closing one closes that contact
    /// only, worded with its own notes ([`detail_of`]), and takes ONE reading
    /// naming that contact and that cartridge's volume. A second close of
    /// the same stay does nothing. The second stay stands in for a
    /// cartridge swapped in: an `Arrived` site differs only in being built
    /// from its own MAM read, which no ungated test has.
    #[test]
    fn a_swapped_cartridge_is_closed_and_swept_on_its_own_contact() {
        let config = config();
        let rows = |conn: &Connection| -> Vec<(i64, Option<i64>, Option<i64>)> {
            let mut stmt = conn
                .prepare("SELECT id, contact_id, volume_id FROM health_logs ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let contact =
            |conn: &Connection, id: i64| -> (Option<String>, Option<String>, Option<i64>) {
                conn.query_row(
                    "SELECT outcome, detail, volume_id FROM cartridge_contacts WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
            };

        // Positive control: a restore that never swaps has one reading.
        let conn = crate::db::open_memory().unwrap();
        let a = volume(&conn, "SUP-A");
        let src = std::cell::RefCell::new(FixtureSource::default());
        let site = ContactSite::new(&config, Operation::RestoreUnit, DEVICE, Medium::NoBackend)
            .with_log_source(&src);
        let mut only = presence(&conn, site, a, "SUP-A", &[]);
        let id = only
            .close(&conn, &config, Operation::RestoreUnit, DEVICE, None)
            .unwrap();
        assert_eq!(rows(&conn).len(), 1);
        assert_eq!(contact(&conn, id), (Some("ok".to_string()), None, Some(a)));

        // Two stays: the first leaves on a damaged slice, the second ends the
        // restore failed.
        let conn = crate::db::open_memory().unwrap();
        let a = volume(&conn, "SUP-A");
        let b = volume(&conn, "SUP-B");
        let src_a = std::cell::RefCell::new(FixtureSource::default());
        let src_b = std::cell::RefCell::new(FixtureSource::default());
        let site_a = ContactSite::new(&config, Operation::RestoreUnit, DEVICE, Medium::NoBackend)
            .with_log_source(&src_a);
        let site_b = ContactSite::new(&config, Operation::RestoreUnit, DEVICE, Medium::NoBackend)
            .with_log_source(&src_b);
        let mut first = presence(&conn, site_a, a, "SUP-A", &["slice 3 damaged here"]);
        let mut second = presence(&conn, site_b, b, "SUP-B", &["supplied slice 3"]);
        let first_id = first
            .close(&conn, &config, Operation::RestoreUnit, DEVICE, None)
            .unwrap();
        assert_eq!(
            contact(&conn, second.guard.as_ref().unwrap().id().unwrap()).0,
            None,
            "closing one stay leaves the other's contact open"
        );
        assert_eq!(
            first.close(&conn, &config, Operation::RestoreUnit, DEVICE, None),
            None,
            "a stay is closed once"
        );
        let refused = TapectlError::Other("1 of 1 units not restored".into());
        let second_id = second
            .close(
                &conn,
                &config,
                Operation::RestoreUnit,
                DEVICE,
                Some(&refused),
            )
            .unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(
            contact(&conn, first_id),
            (
                Some("ok".to_string()),
                Some("slice 3 damaged here".to_string()),
                Some(a)
            )
        );
        assert_eq!(
            contact(&conn, second_id),
            (
                Some("failed".to_string()),
                Some("1 of 1 units not restored; supplied slice 3".to_string()),
                Some(b)
            )
        );
        let readings: Vec<(Option<i64>, Option<i64>)> =
            rows(&conn).into_iter().map(|(_, c, v)| (c, v)).collect();
        assert_eq!(
            readings,
            vec![(Some(first_id), Some(a)), (Some(second_id), Some(b))],
            "one reading per stay, each naming its own contact and volume"
        );
        assert!(src_a.borrow().reads.values().all(|n| *n == 1));
        assert!(src_b.borrow().reads.values().all(|n| *n == 1));
    }
}
