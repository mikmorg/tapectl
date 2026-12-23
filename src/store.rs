//! The storage interface (ADR-0006). A `Store` executes a Layout's entries at
//! contact and reports back — write via `execute`, read via `read_file`, a
//! pre-flight `capacity` oracle, and `confirm`'s keyless integrity chain walk
//! (`docs/design/volume-format-v3.md` §6). `TapeStore` is the first
//! implementation (LTO via the kernel st driver); `WarehouseStore`/
//! `ExportStore` are peers landing later (#72/#73).
//!
//! The trait is deliberately medium-agnostic — the anti-tape-ism test is that
//! a warehouse upload must fit `execute` without violence, and a deposit
//! receipt must fit `confirm` the same way. `MemStore` is the in-memory peer
//! that exercises the *exact same* `confirm` algorithm as `TapeStore`: the
//! chain walk is factored into one shared function, [`chain_walk`], so it is
//! the real algorithm — not a description of it — that the unit tests below
//! (and later, the T7 synthetic-heir harness) exercise with no tape anywhere.

use std::collections::HashMap;
use std::io::{self, Read, Write};

use crate::pass_count::Sha256;
use sha2::Digest;

use crate::error::{Result, TapectlError};
use crate::pipeline::{self, BufferPool};
use crate::tape::ioctl::{
    write_block_retrying, write_error, EarlyWarningState, ReadEnd, TapeDevice, TapePosition,
};
use crate::util::{HashingWriter, TruncatingWriter};

/// The drive's early warning, as [`Store::early_warning`] reports it
/// (`volume-format-v3.md` §5.2; #420).
pub use crate::tape::ioctl::EarlyWarning;
pub use crate::tape::lbp::Protection;
use crate::volume::format;
use crate::volume::layout_model::{pad_to_blocks, Layout, ZoneKind};

/// How thoroughly `confirm` checked the tape
/// (`docs/design/volume-format-v3.md` §6). `Navigable` diffs the front index
/// against the Layout only; `Integrity` additionally hashes every content
/// file's on-tape bytes against the front index's `sha256_encrypted`.
///
/// There is no `Default`: the two callers default differently, and each
/// says which it means. `volume verify` is full unless `--quick`; a write's
/// confirm is quick unless `--full-confirm` ([`Tier::write_confirm`]), or
/// unless the drive refused a write with LBP armed in the session (ADR-0012
/// item 186), which makes it full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Navigable,
    Integrity,
}

impl Tier {
    /// The tier in words, for text an operator reads (issue #357: the
    /// quarantine message printed `Integrity`, Rust's `{:?}`). "full" and
    /// "quick" are the names `volume verify` and `verification_sessions`
    /// already give the two tiers.
    pub fn describe(self) -> &'static str {
        match self {
            Tier::Integrity => "full read-back",
            Tier::Navigable => "quick navigation check",
        }
    }

    /// The tier a write session's post-seal confirm runs at: navigable
    /// unless `full_confirm` (`--full-confirm`, on every command that
    /// writes a tape). This is the caller's ask: the session's confirm
    /// raises it to [`Tier::Integrity`] when the drive refused a write of
    /// that session with Logical Block Protection armed, in any run
    /// (ADR-0012 item 186, `volume::session`'s `tier_after_lbp_refusals`).
    ///
    /// ADR-0012, 2026-10-06 item 1 (issue #387), reversing the 2026-07-22
    /// seal-time default (`v2-open-questions.md` §1.2/§2.4): the full
    /// readback cost ~2.3 h per tape at drive speed on home2, and LTO's
    /// read-after-write already checks drive→medium while execute's inline
    /// hash (L2) checks disk→tapectl. What the quick tier gives up is the
    /// one host→medium end-to-end check (L3) at write time, so a
    /// quick-sealed volume carries no full verify until `volume verify`
    /// runs one; `audit` and `report verify-status` name every sealed
    /// volume that has none.
    pub fn write_confirm(full_confirm: bool) -> Tier {
        if full_confirm {
            Tier::Integrity
        } else {
            Tier::Navigable
        }
    }

    /// The `verification_sessions.verify_type` this tier records.
    pub fn verify_type(self) -> &'static str {
        match self {
            Tier::Integrity => "full",
            Tier::Navigable => "quick",
        }
    }
}

/// The order `confirm` reads the seal marker in (issue #397). Only the
/// physical order changes: the verdict is always judged in §5's order, seal
/// first (`v2-open-questions.md` §2.5's precedence), so a confirm reaches
/// the same [`Evidence`] in either.
///
/// The navigable tier ignores this and always reads File 3 and then the
/// seal: one small read before the gate costs nothing on an unsealed tape,
/// and on a sealed one it saves a rewind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadOrder {
    /// The seal marker first and alone — the precedence gate, so an unsealed
    /// tape stops at one read. For a tape whose seal nothing has just seen:
    /// `volume verify`, and a resume whose recorded seal did not read.
    #[default]
    SealFirst,
    /// The seal marker last, at the end of the single forward pass — for a
    /// tape whose seal this session has just written or just read. After a
    /// write the head is at end of data, and reading the seal first cost a
    /// locate out to it and a second rewind back (~1–3 min on a half-full
    /// LTO-6); read last, the pass reaches it with no extra motion. An
    /// unreadable seal is then found only at the end of the pass — the case
    /// a seal written moments ago with a synchronous filemark makes rare —
    /// and the verdict is the same.
    ///
    /// Chosen over stepping back to the seal from end of data (`MTBSFM 2`):
    /// that needs a backward move the cursor has never made, whose st and
    /// drive behaviour at end of data cannot be exercised off the drive,
    /// while this needs no motion the cursor does not already make.
    SealLast,
}

/// How [`Store::confirm_with`] walks a tape: the tier, the order the seal
/// marker is read in, and — for a full readback that continues an
/// interrupted one (issue #410) — what that one already read back clean and
/// where this one reports each file it reads back clean.
#[derive(Clone, Copy)]
pub struct ConfirmPlan<'a> {
    pub tier: Tier,
    pub order: ReadOrder,
    /// Files an interrupted readback of this tape already read back clean.
    /// Honoured only at the Integrity tier, and only when File 3's bytes
    /// hash, on this read, to what they hashed to then.
    pub resume: Option<&'a Checkpoints>,
    /// Called for every file the walk counts as read back clean, as it
    /// goes (a file skipped on `resume`'s word included) — never for File 3
    /// or the seal, which are read on every walk.
    pub on_passed: Option<&'a dyn Fn(Checkpoint<'_>)>,
    /// The seal marker's on-tape bytes, when the caller already read them
    /// in this same contact (issue #403: a resume's contact check reads the
    /// seal, and the walk used to locate it and read it again). The walk
    /// takes the seal from here and reads every other file from the medium.
    /// They are the bytes at the seal's position under [`Self::ended_after`].
    pub seal: Option<&'a [u8]>,
    /// How the tape ended, as the catalog knows it (#420;
    /// `volume-format-v3.md` §5, §6): `Some(K)` for a short seal at K+1,
    /// `None` for a full seal at the planned position M (`ended_after =
    /// M-1`). The walk reads the seal at `K+1` (§1.2 rule 6: a catalog reader
    /// that knows `ended_after` reads the seal there directly), reads no
    /// position after K (§5.1 R3), and checks that the seal states this same
    /// `ended_after` ([`MismatchKind::EndedAfterDisagrees`]).
    pub ended_after: Option<u32>,
    /// The entry the write read back past the drive's early warning (#420;
    /// §5.2 W9, ADR-0012 item 114): K on a short seal, M-1 on a full seal
    /// after a warning in the last slice. Hashed against File 3 under every
    /// tier — at the navigable tier it is the one content file read — and
    /// never skipped on an interrupted readback's word. `None` for a session
    /// that saw no warning, and for every verify.
    pub readback: Option<u32>,
}

impl std::fmt::Debug for ConfirmPlan<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfirmPlan")
            .field("tier", &self.tier)
            .field("order", &self.order)
            .field("resume", &self.resume.map(|r| r.passed.len()))
            .field("on_passed", &self.on_passed.is_some())
            .field("seal", &self.seal.map(<[u8]>::len))
            .field("ended_after", &self.ended_after)
            .field("readback", &self.readback)
            .finish()
    }
}

impl<'a> ConfirmPlan<'a> {
    /// `tier`, seal first, a full seal — what [`Store::confirm`] runs.
    pub fn new(tier: Tier) -> Self {
        Self {
            tier,
            order: ReadOrder::SealFirst,
            resume: None,
            on_passed: None,
            seal: None,
            ended_after: None,
            readback: None,
        }
    }

    /// The same plan, for a tape that ended after `ended_after` (#420):
    /// `Some(K)` for a short seal at K+1, `None` for a full seal.
    pub fn with_ending(self, ended_after: Option<u32>) -> Self {
        Self {
            ended_after,
            ..self
        }
    }

    /// The same plan, reading `readback` back under every tier: the entry
    /// written past the drive's early warning (#420, ADR-0012 item 114).
    pub fn reading_back(self, readback: Option<u32>) -> Self {
        Self { readback, ..self }
    }

    /// Where the walk reads the seal on a Layout whose planned seal position
    /// is `planned`: M, or K+1 on a short ending.
    pub fn seal_position(&self, planned: u32) -> u32 {
        self.ended_after.map_or(planned, |k| k.saturating_add(1))
    }

    /// The same plan, reading the seal in `order`.
    pub fn with_order(self, order: ReadOrder) -> Self {
        Self { order, ..self }
    }

    /// The same plan, continuing the interrupted readback that left
    /// `resume` (issue #410).
    pub fn resuming(self, resume: Option<&'a Checkpoints>) -> Self {
        Self { resume, ..self }
    }

    /// The same plan, taking the seal marker from `seal` — bytes this
    /// contact already read at the seal position (issue #403) — instead of
    /// the medium.
    pub fn with_seal(self, seal: Option<&'a [u8]>) -> Self {
        Self { seal, ..self }
    }

    /// The same plan, reporting every file read back clean to `on_passed`.
    pub fn checkpointing(self, on_passed: &'a dyn Fn(Checkpoint<'_>)) -> Self {
        Self {
            on_passed: Some(on_passed),
            ..self
        }
    }
}

/// What a full readback had read back clean when it was interrupted
/// (issue #410), for the next one to skip.
///
/// The anchor is `front_index_sha256`, the hash of File 3's true bytes as
/// that readback read them: every entry was hashed against the claims in
/// that front index. A resumed walk always re-reads File 3 and the seal,
/// and honours these only when File 3 hashes the same again — so the seal
/// it judges binds the very claims the skipped files were checked against,
/// and a skipped file's claim is checked to be unchanged as well. The seal
/// and File 3 are never in here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkpoints {
    pub front_index_sha256: String,
    /// Position → the front index's `sha256_encrypted` the file matched.
    pub passed: HashMap<u32, String>,
}

/// One file a full readback read back clean (issue #410): at `position`,
/// matching `sha256` (its front-index claim), in a front index whose true
/// bytes hash to `front_index_sha256`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint<'a> {
    pub position: u32,
    pub sha256: &'a str,
    pub front_index_sha256: &'a str,
}

/// What kind of disagreement a [`Mismatch`] reports. Each variant maps to a
/// distinct step of the `volume-format-v3.md` §6 chain walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MismatchKind {
    /// The seal marker (last file) is absent, unreadable, or fails to parse.
    /// Per the fail-safe reader precedence (`v2-open-questions.md` §2.5)
    /// this is the *normal* signal for an unsealed tape, never an error.
    SealUnreadable,
    /// The front index (File 3) is unreadable or fails to parse.
    FrontIndexUnreadable,
    /// File 3's own §2.5 self-consistency check found a violation.
    FrontIndexInconsistent,
    /// sha256(File 3's true bytes) != the seal marker's `front_index_sha256`
    /// — the tape's two ends disagree (quarantine-grade).
    FrontIndexDivergesFromSeal,
    /// A front-index entry's `{position, type, size_bytes}` disagrees with
    /// the Layout, or a Layout entry is missing from the front index.
    NavigationDisagreement,
    /// (Integrity tier) a content file's on-tape bytes, truncated to the
    /// front index's claimed size, hash to something other than the front
    /// index's `sha256_encrypted` for that position.
    ///
    /// **The bytes came back and they were wrong.** Only that — a read that
    /// never delivered the bytes at all is [`Self::ContentUnreadable`]
    /// (issue #239).
    ContentHashMismatch,
    /// (Integrity tier) a content file could not be read back in full: the
    /// read itself failed, or fewer bytes came back than the front index
    /// claims. **No hash comparison happened**, so this says nothing about
    /// what the bytes ARE.
    ///
    /// Split out of [`Self::ContentHashMismatch`] by issue #239, which is
    /// also why the two sit next to each other: one `MismatchKind` covered
    /// both "the tape's bytes are wrong" and "this drive could not read
    /// them", and the single kind was classified medium-proving. A drive
    /// that clears File 0, the seal marker and the front index and then
    /// faults partway through a slice — a dirty head, a marginal cable —
    /// therefore quarantined a sound cartridge, which is the exact outcome
    /// ADR-0012's amendment exists to prevent.
    ContentUnreadable,
    /// The seal marker's `ended_after` is not the one the catalog knows
    /// (#420; `volume-format-v3.md` §6 step 3): the session's ending for a
    /// write's confirm, `volumes.ended_after` for `volume verify`, NULL (a
    /// full seal) meaning the planned M-1. A seal on a tape that ended before
    /// the planned position is read at `ended_after + 1`, so a seal there
    /// stating another `ended_after` says it is somewhere it was not found.
    /// The catalog and the tape disagree about where the tape ended; that
    /// says nothing about the medium, so it is inconclusive, never a
    /// quarantine.
    EndedAfterDisagrees,
}

impl MismatchKind {
    /// A stable snake_case name for this kind.
    ///
    /// Written to `verification_results.notes` and to `volume verify
    /// --json` (issue #142), so it is part of what an operator's scripts
    /// read back — `{:?}` would be, too, but silently, and would change the
    /// day someone renames a variant. Spelling it out makes that rename a
    /// visible decision.
    pub fn label(self) -> &'static str {
        match self {
            MismatchKind::SealUnreadable => "seal_unreadable",
            MismatchKind::FrontIndexUnreadable => "front_index_unreadable",
            MismatchKind::FrontIndexInconsistent => "front_index_inconsistent",
            MismatchKind::FrontIndexDivergesFromSeal => "front_index_diverges_from_seal",
            MismatchKind::NavigationDisagreement => "navigation_disagreement",
            MismatchKind::ContentHashMismatch => "content_hash_mismatch",
            MismatchKind::ContentUnreadable => "content_unreadable",
            MismatchKind::EndedAfterDisagrees => "ended_after_disagrees",
        }
    }

    /// Whether this kind's `expected`/`actual` are genuinely sha256 hex.
    ///
    /// Only these two compare hashes. For every other kind the strings are
    /// sizes, counts or prose, and writing them into
    /// `verification_results.expected_sha256` / `.actual_sha256` would make
    /// those columns lie about their own type — the exact defect issue #142
    /// exists to end, reintroduced one level down.
    ///
    /// [`Self::ContentUnreadable`] is deliberately NOT here, and that is a
    /// correction rather than a new rule (issue #239): its `expected`/
    /// `actual` are `"file readable"` / `"read failed: …"` and
    /// `"{n} on-tape bytes"` / `"only {n} bytes read back"`. Those strings
    /// were being written into the two sha256 columns for as long as the
    /// read-failure producers shared [`Self::ContentHashMismatch`] — the
    /// #142 lie, on both the verify and the confirm path.
    pub fn compares_hashes(self) -> bool {
        matches!(
            self,
            MismatchKind::ContentHashMismatch | MismatchKind::FrontIndexDivergesFromSeal
        )
    }

    /// Whether this kind is evidence that **the medium is bad**, as opposed
    /// to evidence that *this drive could not read it today*
    /// (ADR-0012, amendment of 2026-09-17, issue #234).
    ///
    /// This is the predicate a failed `volume verify` quarantines on, and
    /// the amendment is explicit that the blanket "a failed verify
    /// quarantines the volume" was too strong: `quarantined` is precisely
    /// what makes a volume stop counting as a copy, so a false quarantine
    /// silently takes real coverage to zero, and a dirty drive could condemn
    /// a library one cartridge at a time. `layout-session.md` states the
    /// hazard in terms — quarantining a good tape is "silent corruption, not
    /// a loud failure".
    ///
    /// The ruling: quarantine only on "a checksum mismatch, or an unreadable
    /// block at a position the layout says carries data". Arm by arm:
    ///
    /// - `ContentHashMismatch` — **yes**. The on-tape bytes hash to
    ///   something other than the front index promises: a checksum
    ///   mismatch, the first half of the ruling verbatim. The bytes came
    ///   back and they were wrong, which no drive fault produces — a drive
    ///   that cannot read returns nothing, not a different sha256.
    /// - `ContentUnreadable` — **no** (issue #239), and this arm overrides
    ///   ADR-0012's own second clause, so read this before changing it.
    ///   The amendment's ruling reads "a checksum mismatch, **or an
    ///   unreadable block at a position the layout says carries data**",
    ///   and until #239 this was one kind with `ContentHashMismatch` on the
    ///   strength of that clause. But the ruling's very next sentence says
    ///   "drive and transport errors are reported and do **not**
    ///   quarantine", and the two clauses contradict each other for exactly
    ///   this event: `chain_walk` raises this kind from a raw `Err` out of
    ///   `read_file` and from a short read, neither of which distinguishes
    ///   a bad tape from a dirty head, a marginal cable, a wrong block size
    ///   or a transient SCSI error. Issue #239 rules the second clause
    ///   controls, for the reason the amendment itself gives: `quarantined`
    ///   is what makes a volume stop counting as a copy, so the cost of
    ///   being wrong is asymmetric — a missed quarantine is found by the
    ///   next verify, a false one silently takes real coverage to zero and
    ///   nothing un-quarantines a volume. The short-read half rides along
    ///   on `FrontIndexUnreadable`'s reasoning below: same event, different
    ///   position, same epistemics. **Ratified 2026-09-17 (issue #239):**
    ///   `docs/adr/0012-...md` carries the correction, so this arm is the
    ///   ADR's own position and not an unratified override — the sentence
    ///   that used to stand here said the opposite and was read by the
    ///   2026-09-18 review as an instruction to reinstate the defect
    ///   (issue #266). Do not "fix" this arm back; the 2026-09-18
    ///   amendment then extended the same rule to `confirm`.
    /// - `FrontIndexDivergesFromSeal` — **yes**. The tape's two ends
    ///   disagree about bytes both of them recorded; its own doc has said
    ///   "(quarantine-grade)" since the chain walk was written.
    /// - `FrontIndexInconsistent` — **yes**. File 3's §2.5 self-consistency
    ///   check failed: the tape's own map contradicts itself, which no
    ///   drive fault produces.
    /// - `NavigationDisagreement` — **yes**. The front index and the Layout
    ///   disagree about a file's position, type or size. Nothing about a
    ///   transport error changes what a successfully read index SAYS.
    /// - `FrontIndexUnreadable` — **no**, and this is the crux. A genuine
    ///   I/O or transport error becomes this variant, and so does a short
    ///   read; neither distinguishes a bad tape from a dirty drive, a wrong
    ///   block size or a transient SCSI error. "We could not read it today"
    ///   is not "the bytes are gone".
    /// - `SealUnreadable` — **no**, and never. Its own doc says an absent or
    ///   unparseable seal marker is the *normal* signal for an unsealed
    ///   tape, "never an error".
    /// - `EndedAfterDisagrees` — **no** (#420). `volume-format-v3.md` §6
    ///   step 3 rules it in terms: the seal's `ended_after` and the
    ///   catalog's disagree about where the tape ended, which "says nothing
    ///   about the medium, so the confirm is inconclusive (never a
    ///   quarantine)".
    ///
    /// Written as an exhaustive `match` with **no wildcard arm** on purpose:
    /// a new variant must fail to compile until someone decides which
    /// side of this line it falls on. The decision is a CTO one (ADR-0012),
    /// not a default. That is what surfaced issue #239 — splitting
    /// `ContentUnreadable` out could not be done silently.
    pub fn proves_medium_bad(self) -> bool {
        match self {
            MismatchKind::ContentHashMismatch => true,
            MismatchKind::FrontIndexDivergesFromSeal => true,
            MismatchKind::FrontIndexInconsistent => true,
            MismatchKind::NavigationDisagreement => true,
            MismatchKind::ContentUnreadable => false,
            MismatchKind::FrontIndexUnreadable => false,
            MismatchKind::SealUnreadable => false,
            MismatchKind::EndedAfterDisagrees => false,
        }
    }
}

/// One disagreement `confirm` found, at a specific tape position. Kept
/// minimal and `Debug`-printable — a report structure, not a control type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The tape file position the disagreement concerns.
    pub position: u32,
    pub kind: MismatchKind,
    /// What was expected (a hash, a size, a count, or a plain description).
    pub expected: String,
    /// What was actually found.
    pub actual: String,
}

impl Mismatch {
    /// One mismatch as a line of text, in the shape `volume verify` prints
    /// its own: `position N: <kind> — expected X, found Y`. The kind is
    /// [`MismatchKind::label`], the stable name `--json` also carries, so an
    /// operator can match the two (issue #357: this used to be `{:?}`).
    pub fn describe(&self) -> String {
        format!(
            "position {}: {} — expected {}, found {}",
            self.position,
            self.kind.label(),
            self.expected,
            self.actual
        )
    }
}

/// What `confirm` found.
///
/// `tier` is the tier that was *requested*, not necessarily achieved — it is
/// what `verification_sessions.verify_type` records (Integrity -> `full`,
/// Navigable -> `quick`, ADR-0001). Whether that tier was actually achieved
/// is read off `mismatches`: empty means a clean pass; any entry means the
/// tape failed at (or before) the step that entry describes — including a
/// wholly absent seal marker, reported as a `SealUnreadable` mismatch rather
/// than as an `Err`. Callers (the T6 write session) decide pass/quarantine
/// from `mismatches`, never from `tier` alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub tier: Tier,
    pub files_checked: u32,
    /// Of `files_checked`, the files that read back and matched what binds
    /// them (review 15 #44): counted in the walk where each passes, never
    /// `files_checked` less the mismatches, which are not one per file.
    pub files_passed: u32,
    pub mismatches: Vec<Mismatch>,
}

impl Evidence {
    /// The mismatches that prove **the medium is bad**, in walk order
    /// ([`MismatchKind::proves_medium_bad`], ADR-0012's 2026-09-17
    /// amendment). Empty means either a clean pass or a failure that says
    /// nothing about the tape — a dirty drive, a wrong block size, a
    /// transient SCSI error, a tape not loaded.
    ///
    /// This is the question a failed `volume verify` actually asks, so it
    /// lives next to the classification rather than as an `any()` at the
    /// call site: one predicate, one place, and adding a caller cannot
    /// reintroduce the blanket rule the amendment rejected.
    ///
    /// **Empty whenever the seal and the catalog disagree about where the
    /// tape ended** ([`Self::ending_disagrees`], #420): `volume-format-v3.md`
    /// §6 rules that confirm inconclusive, never a quarantine. The tape's own
    /// seal then says positions past its `ended_after` are not part of it,
    /// and the walk, reading under the catalog's ending, may have compared
    /// some of them; a quarantine is the one destructive verdict, and an
    /// inconclusive one counts no copy and completes no write. Every
    /// mismatch stays in [`Self::mismatches`] — this withholds the verdict,
    /// not the findings. (Coordinator's ruling, #420 worker J.)
    pub fn medium_evidence(&self) -> Vec<&Mismatch> {
        if self.ending_disagrees() {
            return Vec::new();
        }
        self.mismatches
            .iter()
            .filter(|m| m.kind.proves_medium_bad())
            .collect()
    }

    /// Whether the evidence proves the medium is bad — the quarantine
    /// verdict, as a bool: some mismatch proves it, and the seal and the
    /// catalog agree about where the tape ended. See
    /// [`Evidence::medium_evidence`].
    pub fn proves_medium_bad(&self) -> bool {
        !self.medium_evidence().is_empty()
    }

    /// Whether the walk found [`MismatchKind::EndedAfterDisagrees`]: the
    /// seal states another `ended_after` than the catalog's (#420). Such
    /// evidence is never a quarantine.
    pub fn ending_disagrees(&self) -> bool {
        self.mismatches
            .iter()
            .any(|m| m.kind == MismatchKind::EndedAfterDisagrees)
    }
}

/// The validate-time capacity oracle (`layout-session.md` validation point 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityReport {
    pub usable_bytes: u64,
}

/// A medium that executes a Layout's entries at contact and can attest to
/// what it holds afterward.
pub trait Store {
    /// The usable capacity available for a Layout to fit inside
    /// (`Layout::validate`'s capacity oracle).
    fn capacity(&mut self) -> Result<CapacityReport>;

    /// Stream `len` bytes from `src`, followed by a file mark. `sync`
    /// requests a synchronous (durable) file mark — v2 uses this only for
    /// the seal marker; every other v2 entry uses `sync=false` (the final
    /// flush covers everything written before it; v1's op-envelope sync
    /// marks are a caller choice unrelated to this trait). Returns the
    /// number of bytes committed to the medium, including any block padding.
    ///
    /// Past the drive's early warning the store retries every block st
    /// refuses, itself (`volume-format-v3.md` §5.2 W2), and returns `Ok` for
    /// an entry whose blocks and filemark were all accepted; the warning is
    /// then [`Self::early_warning`], never an error. A full medium is an
    /// `Err` ([`TapectlError::MediumFull`]) only when the store could not
    /// finish: the hard end (more than 16 refusals of one block in a row) or
    /// a refused filemark, which is never retried (W3). There is no salvage
    /// path (ADR-0007); the caller turns that into a clean abort to an
    /// unsealed tape.
    fn execute(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64>;

    /// The drive's early warning (#420; `layout-session.md`, the Store
    /// seam): `None` until the store's first refused block write, then
    /// `Some` for the rest of the STORE'S life — sticky, not reset by a
    /// reposition, because a store is opened for one contact and the
    /// warning is a fact about that contact's medium. A new store over the
    /// same cartridge (a resumed session) starts at `None`: past the
    /// warning, the drive refuses its first block write there again. The
    /// write session asks after every `Written` entry.
    ///
    /// The default is `None`: a store with no early warning (the
    /// [`Self::eod_at_or_before`] pattern).
    fn early_warning(&self) -> Option<EarlyWarning> {
        None
    }

    /// What this store's open decided about Logical Block Protection (#388;
    /// ADR-0012 items 161-165): [`Protection::Lbp`] when the drive checks
    /// every block written, [`Protection::Unavailable`] with the reason when
    /// it was tried and could not be armed. The write session records it on
    /// the volume (`volumes.write_lbp`, migration 041). The default is
    /// [`Protection::NotApplicable`]: a store with no drive to arm, whose
    /// session records nothing.
    fn protection(&self) -> Protection {
        Protection::NotApplicable
    }

    /// The drive's logical object position — blocks and filemarks from the
    /// beginning of the tape (READ POSITION) — asked by a write session after
    /// [`TapectlError::LbpRefusal`] to find the file holding the first block
    /// the drive did not accept (item 174). `Ok(None)` is a store that cannot
    /// tell, the default: the session then does not retry.
    fn logical_position(&mut self) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Item 175's fallback policy: arm LBP_R for the confirm of a session
    /// that wrote with LBP. `Ok(true)` when the store's reads are checked
    /// from here on; `Ok(false)`, the default, when there is nothing to arm.
    fn arm_read_check(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Run the keyless integrity chain walk (`volume-format-v3.md` §6)
    /// against `layout` at the requested `tier`. Never fails with `Err` over
    /// tape *content* — every disagreement, including a wholly absent or
    /// unparseable seal marker, is recorded in the returned [`Evidence`]
    /// rather than propagated (fail-safe precedence, `v2-open-questions.md`
    /// §2.5). An `Err` here means `layout` itself is malformed (no
    /// front-index or seal-marker entry) — a caller bug, not a tape
    /// condition.
    ///
    /// Provided by [`chain_walk`] via [`Self::read_file`] — the algorithm is
    /// medium-agnostic (the walk only needs to read a file at a position),
    /// so every impl gets the identical, real chain-walk code for free
    /// (T6 review finding #1: `TapeStore` and `MemStore` previously
    /// duplicated this exact body). Override only if a medium needs a
    /// genuinely different confirm strategy (e.g. a future `WarehouseStore`'s
    /// deposit receipt, `layout-session.md`'s Store seam) — TapeStore and
    /// MemStore both take the default.
    fn confirm(&mut self, layout: &Layout, tier: Tier) -> Result<Evidence> {
        self.confirm_with(layout, ConfirmPlan::new(tier))
    }

    /// [`Self::confirm`] with the rest of the plan spelled out: the read
    /// order (issue #397). The one method a store overrides to change how it
    /// confirms — [`Self::confirm`] only delegates here, and the write
    /// session calls this.
    fn confirm_with(&mut self, layout: &Layout, plan: ConfirmPlan<'_>) -> Result<Evidence> {
        // Issue #386: every byte read back counts toward the caller's
        // progress phase (`confirm`, `verify`), and the file being read is
        // its current item. No-ops with no progress session.
        let files = layout.entries.len();
        // The cached seal is the one at the seal's position under the plan's
        // ending: K+1 on a short tape (#420), where the walk reads it.
        let seal_pos = layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .map(|e| plan.seal_position(e.position as u32));
        let mut cached = plan.seal;
        chain_walk(layout, plan, |position, sink| {
            if Some(position) == seal_pos {
                if let Some(bytes) = cached.take() {
                    sink.write_all(bytes)
                        .map_err(|e| TapectlError::Other(format!("sink write: {e}")))?;
                    return Ok(bytes.len() as u64);
                }
            }
            crate::progress::item(format!("file {position} of {files}"));
            let mut counted = crate::progress::CountingWriter(sink);
            self.read_file(position, &mut counted)
        })
    }

    /// Read the tape file at `position` (0-indexed), streaming its bytes
    /// into `sink` as they are read rather than buffering the whole file.
    /// Returns the total bytes read (the on-tape length, padding included —
    /// trimming to the true size is the caller's job).
    fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64>;

    /// The first `max_bytes` of the file at `position`, or the whole file if
    /// it is shorter. Returns the byte count delivered.
    ///
    /// The default reads the whole file through a bounded sink — correct on
    /// any store, and what `MemStore` uses. A tape overrides it to stop
    /// reading after the first block(s): `catalog rebuild --key <escrow>`
    /// attests escrow coverage by trial-decrypting one slice *header* per
    /// stage set (#137), and a slice can be tens of gigabytes.
    fn read_file_head(
        &mut self,
        position: u32,
        max_bytes: u64,
        sink: &mut dyn Write,
    ) -> Result<u64> {
        struct Head<'a> {
            inner: &'a mut dyn Write,
            remaining: u64,
            written: u64,
        }
        impl Write for Head<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let take = (buf.len() as u64).min(self.remaining) as usize;
                if take > 0 {
                    self.inner.write_all(&buf[..take])?;
                    self.remaining -= take as u64;
                    self.written += take as u64;
                }
                // Report the whole buffer consumed so the producer keeps
                // going to the file mark; we simply stop forwarding.
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }
        let mut head = Head {
            inner: sink,
            remaining: max_bytes,
            written: 0,
        };
        self.read_file(position, &mut head)?;
        Ok(head.written)
    }

    /// Position the store for a resumed write session immediately before
    /// tape file `file_index` (0-indexed): the next `execute()` call becomes
    /// that file. Anything previously recorded at or after `file_index` is
    /// discarded — a resumed session repositions only to what its own DB
    /// cursor already confirms is durably written
    /// (`docs/design/layout-session.md`'s two-case cursor rule: BOT if zero
    /// slices were written, else `front_zone_len + written_slices`), never
    /// forward past it. A fresh (non-resumed) session that never reads
    /// anything first would not need this either — it would start writing
    /// from position 0 implicitly, by virtue of never having written
    /// anything yet.
    ///
    /// Issue #27 adds one exception: `write::check_fresh_write_contact`
    /// reads File 0 (and possibly a seal-marker position) before a fresh
    /// `volume_init`/`volume_write`'s first write, which moves `TapeStore`'s
    /// physical head. Both callers therefore call `reposition_for_resume(0)`
    /// once, immediately after a passing check, to undo that probe and
    /// land back at BOT before `execute` ever runs — `file_index = 0` is a
    /// pure "go to BOT" for both `Store` impls, identical to what a fresh
    /// session that skipped the check would have started at anyway.
    ///
    /// No pre-T6 caller needed this (nothing could resume a session before
    /// now), so this is an additive method on an existing trait, not a
    /// behavior change to `execute`/`confirm`/`read_file`/`capacity`.
    ///
    /// For `TapeStore`: rewind + forward-space `file_index` filemarks. On
    /// real tape, writing after forward-spacing to a filemark boundary
    /// begins a new recording there; the exact hardware behavior (does a
    /// fresh EOD orphan what was physically beyond the old one, per
    /// `v2-open-questions.md` §3.2's "stale-tail unreachability"?) is
    /// deferred to the LTO-6 validation session
    /// (`docs/lto6-validation-checklist.md`) like the rest of real
    /// EOT/EOD behavior — mhvtl cannot exercise this either. For `MemStore`:
    /// truncates `files`/`syncs` to `file_index` entries, which is exactly
    /// "discard anything at or after this position" for an in-memory
    /// recording, and is what makes the resume cursor rule unit-testable
    /// with no tape anywhere.
    fn reposition_for_resume(&mut self, file_index: u32) -> Result<()>;

    /// [`Self::reposition_for_resume`] to `file_index`, or to the end of
    /// what the medium really holds if that comes first — returning the
    /// file index the next `execute` writes (issue #403). A resumed write
    /// must continue from what is ON the tape: every file but the seal ends
    /// with an immediate filemark, so after a power loss or a bus reset the
    /// tape can hold fewer files than the catalog recorded written. Never
    /// moves past `file_index`.
    ///
    /// The default trusts `file_index` — a store with no way to count what
    /// it holds.
    fn reposition_at_most(&mut self, file_index: u32) -> Result<u32> {
        self.reposition_for_resume(file_index)?;
        Ok(file_index)
    }

    /// Whether the medium is PROVABLY blank: end of data at the beginning
    /// of the tape (issue #400). Asked only after File 0 could not be read,
    /// because the st driver fails that read with the same EIO for a blank
    /// tape (BLANK CHECK at BOT), for a medium error on a recorded one, and
    /// for a tape written in another block size — and only the first is
    /// consent to write from BOT (ADR-0003 fails closed).
    ///
    /// `Ok(false)` is "no evidence", never "not blank": the default, for a
    /// store that cannot tell, so the caller refuses. Moves the head; the
    /// next read or write repositions as usual.
    fn blank_at_bot(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Whether the medium's own status says it ended at or before the start
    /// of tape file `position`: END OF DATA, with fewer files recorded than
    /// `position` needs (issue #460). Asked only right AFTER a read of
    /// `position` failed, to tell "there is no file there" from "there is
    /// one and the drive could not read it" -- st fails a read with the
    /// same EIO for both, and a seal marker that is merely unreadable is not
    /// an absent one (ADR-0003 fails closed).
    ///
    /// `Ok(false)` is "no evidence", never "there is a file": the default,
    /// for a store that cannot tell, so the caller treats the failure as an
    /// unreadable file. Moves nothing; the answer is the state the failed
    /// read left.
    fn eod_at_or_before(&mut self, position: u32) -> Result<bool> {
        let _ = position;
        Ok(false)
    }

    /// How many whole files the medium holds, counted by the filemarks from
    /// the beginning of the tape — the number `N` whose last file, `N - 1`,
    /// is where `volume-format-v3.md` §1.2 rule 6 finds a seal on a medium
    /// that ends before the planned one ([`locate_seal`], #420). Asked only
    /// right after [`Self::eod_at_or_before`] said yes: st's own file count
    /// at END OF DATA (`MTIOCGET`'s `mt_fileno`, the count
    /// [`Self::reposition_at_most`] takes), where a file with no filemark
    /// after it is no file. Moves nothing.
    ///
    /// `Ok(None)` is "no evidence": the default, for a store that cannot
    /// count, and a store whose status does not show END OF DATA.
    fn files_on_medium(&mut self) -> Result<Option<u32>> {
        Ok(None)
    }

    /// Erase the medium (`cartridge erase`, ADR-0012 2026-10-12 items 51
    /// and 52). Moves the head; the next read repositions as usual.
    ///
    /// [`EraseMode::Short`] is the default for every store: rewind, then
    /// one synchronous filemark at the beginning of the tape — `mt rewind;
    /// mt weof 1`, what `scripts/lifecycle-suite.sh --erase short` does.
    /// File 0 then reads EMPTY (`session::ContactOutcome::EmptyFileZero`)
    /// and the old end of data is gone, so nothing past it can be read or
    /// mistaken for a volume; the bytes are not overwritten.
    ///
    /// [`EraseMode::Long`] is the st driver's long erase of the whole
    /// medium (`mt erase`): hours on real LTO. A store that cannot do it
    /// refuses, so the default does.
    fn erase(&mut self, mode: EraseMode) -> Result<()> {
        match mode {
            EraseMode::Short => {
                self.reposition_for_resume(0)?;
                self.execute(&mut io::empty(), 0, true)?;
                Ok(())
            }
            EraseMode::Long => Err(TapectlError::Other(
                "this store cannot long-erase a medium".to_string(),
            )),
        }
    }
}

/// Test support (S3, ADR-0012 item 339): the [`Store`] methods a test
/// wrapper hands, unchanged, to the store it wraps, named once instead of
/// written out. `delegate_store!(inner: capacity, execute, read_file)` in an
/// `impl Store for …` block forwards each named method to `self.inner`. A
/// method not named keeps the trait's default, exactly as when the wrapper
/// wrote its delegations by hand, so a wrapper names what it delegated
/// before and writes only its hooks.
#[doc(hidden)]
#[macro_export]
macro_rules! delegate_store {
    ($field:tt: $($method:ident),+ $(,)?) => {
        $( $crate::delegate_store!(@one $field $method); )+
    };
    (@one $f:tt capacity) => {
        fn capacity(&mut self) -> $crate::error::Result<$crate::store::CapacityReport> {
            self.$f.capacity()
        }
    };
    (@one $f:tt execute) => {
        fn execute(
            &mut self,
            src: &mut dyn ::std::io::Read,
            len: u64,
            sync: bool,
        ) -> $crate::error::Result<u64> {
            self.$f.execute(src, len, sync)
        }
    };
    (@one $f:tt early_warning) => {
        fn early_warning(&self) -> ::std::option::Option<$crate::store::EarlyWarning> {
            self.$f.early_warning()
        }
    };
    (@one $f:tt protection) => {
        fn protection(&self) -> $crate::store::Protection {
            self.$f.protection()
        }
    };
    (@one $f:tt logical_position) => {
        fn logical_position(&mut self) -> $crate::error::Result<::std::option::Option<u64>> {
            self.$f.logical_position()
        }
    };
    (@one $f:tt arm_read_check) => {
        fn arm_read_check(&mut self) -> $crate::error::Result<bool> {
            self.$f.arm_read_check()
        }
    };
    (@one $f:tt confirm) => {
        fn confirm(
            &mut self,
            layout: &$crate::volume::layout_model::Layout,
            tier: $crate::store::Tier,
        ) -> $crate::error::Result<$crate::store::Evidence> {
            self.$f.confirm(layout, tier)
        }
    };
    (@one $f:tt confirm_with) => {
        fn confirm_with(
            &mut self,
            layout: &$crate::volume::layout_model::Layout,
            plan: $crate::store::ConfirmPlan<'_>,
        ) -> $crate::error::Result<$crate::store::Evidence> {
            self.$f.confirm_with(layout, plan)
        }
    };
    (@one $f:tt read_file) => {
        fn read_file(
            &mut self,
            position: u32,
            sink: &mut dyn ::std::io::Write,
        ) -> $crate::error::Result<u64> {
            self.$f.read_file(position, sink)
        }
    };
    (@one $f:tt read_file_head) => {
        fn read_file_head(
            &mut self,
            position: u32,
            max_bytes: u64,
            sink: &mut dyn ::std::io::Write,
        ) -> $crate::error::Result<u64> {
            self.$f.read_file_head(position, max_bytes, sink)
        }
    };
    (@one $f:tt reposition_for_resume) => {
        fn reposition_for_resume(&mut self, file_index: u32) -> $crate::error::Result<()> {
            self.$f.reposition_for_resume(file_index)
        }
    };
    (@one $f:tt reposition_at_most) => {
        fn reposition_at_most(&mut self, file_index: u32) -> $crate::error::Result<u32> {
            self.$f.reposition_at_most(file_index)
        }
    };
    (@one $f:tt blank_at_bot) => {
        fn blank_at_bot(&mut self) -> $crate::error::Result<bool> {
            self.$f.blank_at_bot()
        }
    };
    (@one $f:tt eod_at_or_before) => {
        fn eod_at_or_before(&mut self, position: u32) -> $crate::error::Result<bool> {
            self.$f.eod_at_or_before(position)
        }
    };
    (@one $f:tt files_on_medium) => {
        fn files_on_medium(&mut self) -> $crate::error::Result<::std::option::Option<u32>> {
            self.$f.files_on_medium()
        }
    };
    (@one $f:tt erase) => {
        fn erase(&mut self, mode: $crate::store::EraseMode) -> $crate::error::Result<()> {
            self.$f.erase(mode)
        }
    };
}

/// How [`Store::erase`] erases (ADR-0012 2026-10-12 item 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseMode {
    /// A filemark at the beginning of the tape (seconds). The default.
    Short,
    /// The whole medium (hours on LTO): for a cartridge that leaves the
    /// operator's hands.
    Long,
}

impl EraseMode {
    /// The word the report, the event and `--json` use.
    pub fn as_str(self) -> &'static str {
        match self {
            EraseMode::Short => "short",
            EraseMode::Long => "long",
        }
    }
}

/// The most bytes a reader holds in memory for one of the small files it
/// parses — File 0 (the ID thunk), File 3 (the front index), the seal marker
/// (issue #400). Each is a few kilobytes and one block on tape; a front index
/// for a full tape is about 54 KB. A file at that position larger than this
/// is not one of them — `scripts/lto6-fill.sh` leaves a 2.5 TB File 0 in
/// tapectl's own block size — and reading it whole into a `Vec` would run the
/// host out of memory, so the read stops at the cap instead.
pub const SMALL_FILE_CAP: u64 = 16 * 1024 * 1024;

/// What [`read_small`] found at a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmallRead {
    /// The whole file, on-tape (block-padded) bytes.
    Bytes(Vec<u8>),
    /// More than [`SMALL_FILE_CAP`] bytes: not a tapectl ID thunk, front
    /// index or seal marker. Nothing past the cap was read.
    Oversized,
}

/// Read the small file at `position` whole, holding at most
/// [`SMALL_FILE_CAP`] + 1 bytes and reading no further than that on a tape
/// ([`Store::read_file_head`]).
pub fn read_small(store: &mut dyn Store, position: u32) -> Result<SmallRead> {
    let mut bytes = Vec::new();
    store.read_file_head(position, SMALL_FILE_CAP + 1, &mut bytes)?;
    if bytes.len() as u64 > SMALL_FILE_CAP {
        Ok(SmallRead::Oversized)
    } else {
        Ok(SmallRead::Bytes(bytes))
    }
}

/// [`read_small`], with an oversized file as an error naming `what` was
/// expected there.
pub fn read_small_bytes(store: &mut dyn Store, position: u32, what: &str) -> Result<Vec<u8>> {
    match read_small(store, position)? {
        SmallRead::Bytes(b) => Ok(b),
        SmallRead::Oversized => Err(oversized(position, what)),
    }
}

fn oversized(position: u32, what: &str) -> TapectlError {
    TapectlError::Other(format!(
        "tape file {position} is larger than {} MiB, so it is not a tapectl {what}; \
         stopped reading it there rather than hold it in memory",
        SMALL_FILE_CAP / (1024 * 1024)
    ))
}

/// What [`locate_seal`] found where `volume-format-v3.md` §1.2 rule 6 looks
/// for the seal marker: raw, unparsed. Whether the bytes are a seal, and
/// which seal a reader accepts at that position (full at the planned one, a
/// short seal only before it), is the parser's and the caller's
/// (`format.rs`, §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealLocation {
    /// A file was read where the seal would be: at the planned position, or,
    /// on a medium that ends before it, the last file on the medium
    /// (`position` below the planned one). Its block-padded bytes, which may
    /// be empty (a filemark-only file) and may or may not parse as a seal.
    File { position: u32, bytes: Vec<u8> },
    /// A file larger than [`SMALL_FILE_CAP`] is there: no seal marker, and
    /// nothing past the cap was read.
    Oversized { position: u32 },
    /// No file at all: the medium shows END OF DATA at or before the planned
    /// position, and holds no file.
    Absent,
    /// A read failed and nothing shows there is no file there (#460): the
    /// planned position with no END OF DATA proven at or before it, the last
    /// file on the medium, or a medium that ends before the planned position
    /// but whose files the store cannot count. There may be a seal the drive
    /// cannot read just now. NEVER absent: no caller reads it as unsealed.
    Unreadable { position: u32, error: String },
}

impl SealLocation {
    /// Where the file was read or failed to read; `None` for
    /// [`Self::Absent`].
    pub fn position(&self) -> Option<u32> {
        match self {
            Self::File { position, .. }
            | Self::Oversized { position }
            | Self::Unreadable { position, .. } => Some(*position),
            Self::Absent => None,
        }
    }
}

/// Find the seal marker's file by `volume-format-v3.md` §1.2 rule 6 (#420):
/// the one implementation over the [`Store`] trait, for every reader that
/// needs the seal (`layout-session.md`, the Store seam). `planned` is the
/// planned position: File 0's `[layout] seal_marker`, File 3's
/// `seal_marker` entry, or the catalog's Layout.
///
/// 1. Read the file at `planned` ([`read_small`]: bounded).
/// 2. When that read fails, or reads nothing — st answers a read AT end of
///    data with 0 bytes, as it does a filemark-only file (#327) — ask the
///    store whether its medium ends at or before `planned`
///    ([`Store::eod_at_or_before`]). If it does, the medium holds `N`
///    whole files ([`Store::files_on_medium`]: st's file count at END OF
///    DATA, a file with no filemark after it not counted) and the seal is
///    the last, `N - 1`: read it. `N = 0` is [`SealLocation::Absent`].
/// 3. A failed read with no END OF DATA shown at or before `planned`, an
///    empty read whose END OF DATA question itself fails, or a medium that
///    ends there but cannot be counted, is [`SealLocation::Unreadable`] —
///    never absent (#460), and never a filemark-only file.
///
/// It moves the head only by the store's own reads: on a tape, rewinds and
/// spaces over filemarks. Never READ POSITION or LOCATE.
pub fn locate_seal(store: &mut dyn Store, planned: u32) -> SealLocation {
    let failed = match read_small(store, planned) {
        Ok(SmallRead::Bytes(bytes)) if !bytes.is_empty() => {
            return SealLocation::File {
                position: planned,
                bytes,
            }
        }
        Ok(SmallRead::Bytes(empty)) => match store.eod_at_or_before(planned) {
            // A filemark-only file, not the end of the medium.
            Ok(false) => {
                return SealLocation::File {
                    position: planned,
                    bytes: empty,
                }
            }
            Ok(true) => None,
            // Could not tell which: never read as either (#460, T9).
            Err(e) => {
                return SealLocation::Unreadable {
                    position: planned,
                    error: format!(
                        "read nothing, and whether the medium ends there could not be told: {e}"
                    ),
                }
            }
        },
        Ok(SmallRead::Oversized) => return SealLocation::Oversized { position: planned },
        Err(e) => {
            if !store.eod_at_or_before(planned).unwrap_or(false) {
                return SealLocation::Unreadable {
                    position: planned,
                    error: e.to_string(),
                };
            }
            Some(e)
        }
    };

    // The medium ends at or before the planned position: the seal, if
    // there is one, is the last file on it.
    let files = match store.files_on_medium() {
        Ok(Some(n)) if n <= planned => n,
        counted => {
            let why = match counted {
                Err(e) => format!("counting them failed: {e}"),
                Ok(Some(n)) => format!("the store counts {n}, not fewer than {planned}"),
                Ok(None) => "the store cannot count them".to_string(),
            };
            let read = failed.map_or_else(|| "read nothing".to_string(), |e| e.to_string());
            return SealLocation::Unreadable {
                position: planned,
                error: format!(
                    "{read}; the medium ends at or before file {planned}, but the files on it \
                     are not known: {why}"
                ),
            };
        }
    };
    let Some(last) = files.checked_sub(1) else {
        return SealLocation::Absent;
    };
    match read_small(store, last) {
        Ok(SmallRead::Bytes(bytes)) => SealLocation::File {
            position: last,
            bytes,
        },
        Ok(SmallRead::Oversized) => SealLocation::Oversized { position: last },
        Err(e) => SealLocation::Unreadable {
            position: last,
            error: e.to_string(),
        },
    }
}

/// A sink for one small parsed file inside the chain walk: it keeps up to
/// [`SMALL_FILE_CAP`] bytes and fails the write past that, which stops a
/// tape read at its next block (issue #400).
struct SmallSink<'a> {
    bytes: &'a mut Vec<u8>,
}

impl Write for SmallSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if (self.bytes.len() + buf.len()) as u64 > SMALL_FILE_CAP {
            return Err(io::Error::other(format!(
                "larger than {} MiB: not a tapectl file",
                SMALL_FILE_CAP / (1024 * 1024)
            )));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The §5 chain walk, shared by every `Store` impl's `confirm` so the exact
/// algorithm — not a re-description of it — is what both `TapeStore` (via
/// hardware/mhvtl) and `MemStore` (via the unit tests below and the future
/// T7 synthetic-heir harness) run. `read` streams one tape file's on-tape
/// (still block-padded) bytes by position into the given sink, mirroring
/// `Store::read_file`'s own signature exactly (confirm's default impl is a
/// direct pass-through to it) — any `Err` it returns is folded into the
/// walk's fail-safe verdict rather than propagated — reading past what a
/// store actually holds is exactly the "absent" case for the seal marker,
/// and an ordinary read failure for anything else.
///
/// Buffering is decided HERE, per file, not by the caller (issue #86): the
/// seal marker and the front index (File 3) are parsed as TOML, so their
/// true bytes are genuinely needed — both are small and bounded (a front
/// index is ≈54 KB for a full tape), so buffering them into a `Vec` is
/// correct and cheap. Every other (content) file is only ever hashed, never
/// otherwise inspected — these are the potentially multi-GB slices/
/// envelopes, so they stream through a hash-only sink
/// (`TruncatingWriter<HashingWriter<io::Sink>>`, discarding into
/// `io::sink()`) that never materializes the file, trimming block padding
/// to the front index's claimed `size_bytes` as the bytes arrive exactly
/// like `restore.rs::restore_one_slice_inner`'s ciphertext pass does.
///
/// **Read order (issues #389, #397).** Everything except the seal marker is
/// read in ascending position order: at the Integrity tier the files ahead
/// of File 3 (0, 1, 2: the ID thunk, system guide and RESTORE.sh), then
/// File 3, then every content file after it — on a tape, the single forward
/// pass from BOP `volume-format-v3.md` §6 describes, where it used to be a
/// rewind and locate per file. The files ahead of File 3 cannot be checked
/// until File 3 says what they should hash to, so they are HELD — they are
/// the small generated front-zone files, bounded by [`AHEAD_OF_INDEX_CAP`]
/// — and checked in step 4 in the front index's own order, so every
/// mismatch, its kind, its order and `files_checked` are exactly what
/// reading them in step 4 would give. A file the Layout does not list ahead
/// of File 3, or one too large to hold, is simply read in step 4 as before.
///
/// The seal marker is read where [`ConfirmPlan::order`] says: first and
/// alone ([`ReadOrder::SealFirst`]: one locate to it, then a rewind for the
/// pass), or last ([`ReadOrder::SealLast`], and always at the navigable
/// tier: the pass reaches it with no extra motion). Wherever it is READ, it
/// is JUDGED first — the precedence gate (§2.5: absent, unparseable or
/// refused means unsealed, and that alone is the verdict). So the walk is
/// split in two: [`walk_from_index`] reads and judges everything the seal
/// does not decide, and [`judge`] puts the seal's verdict in front of it —
/// or, for a seal that fails the gate, in place of it, discarding whatever
/// was read after it. The [`Evidence`] is identical in either order.
///
/// **The ending (#420, 1.6.0).** The walk reads the tape as far as
/// [`ConfirmPlan::ended_after`]: the seal at `ended_after + 1` (K+1 on a short
/// tape, M on a full one), content files at or before `ended_after`, and
/// nothing after it (`volume-format-v3.md` §5.1, §6). File 3 and the Layout
/// are both the plan, so step 3 still compares them whole. The seal must state
/// the same `ended_after` ([`MismatchKind::EndedAfterDisagrees`]).
/// [`ConfirmPlan::readback`] is hashed under every tier (§5.2 W9).
fn chain_walk<F>(layout: &Layout, plan: ConfirmPlan<'_>, mut read: F) -> Result<Evidence>
where
    F: FnMut(u32, &mut dyn Write) -> Result<u64>,
{
    let tier = plan.tier;
    let seal_entry = layout
        .entries
        .iter()
        .find(|e| matches!(e.kind, ZoneKind::SealMarker))
        .ok_or_else(|| TapectlError::Other("layout has no seal_marker entry".into()))?;
    let fi_entry = layout
        .entries
        .iter()
        .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
        .ok_or_else(|| TapectlError::Other("layout has no front_index entry".into()))?;
    let planned_seal = seal_entry.position as u32;
    let fi_pos = fi_entry.position as u32;
    let Some(fi_true_len) = fi_entry.size_bytes else {
        return Err(TapectlError::Other(
            "layout's front_index entry has no size_bytes".into(),
        ));
    };
    let fi_true_len = fi_true_len as usize;
    let ending = WalkEnding::of(&plan, fi_pos, planned_seal)?;

    // Step 1 (§5.1), when it is read first: the gate, before anything else
    // moves. An unsealed tape stops here, at one read.
    let seal_first = tier == Tier::Integrity && plan.order == ReadOrder::SealFirst;
    let early = if seal_first {
        match read_seal(ending, &mut read) {
            SealRead::Refused {
                files_checked,
                mismatch,
            } => {
                return Ok(Evidence {
                    tier,
                    files_checked,
                    files_passed: 0,
                    mismatches: vec![mismatch],
                })
            }
            bound => Some(bound),
        }
    } else {
        None
    };

    let rest = walk_from_index(layout, plan, fi_pos, ending, fi_true_len, &mut read)?;

    let seal = match early {
        Some(seal) => seal,
        None => read_seal(ending, &mut read),
    };
    Ok(judge(tier, fi_pos, ending, seal, rest))
}

/// Where the tape ended, as the walk's plan knows it (#420;
/// `volume-format-v3.md` §5, §6): every position the walk reads for
/// content is at or before `ended_after`, and the seal is the file right
/// after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WalkEnding {
    /// The last file before the seal: the plan's K on a short ending, M-1
    /// on a full one.
    ended_after: u32,
    /// The entry to read back past the early warning (§5.2 W9), checked to
    /// be a content file at or before `ended_after`.
    readback: Option<u32>,
}

impl WalkEnding {
    /// The plan's ending on a Layout whose front index is at `fi_pos` and
    /// whose seal is planned at `planned_seal`. An `ended_after` that is not
    /// a position after File 3 and before M, or a readback position that is
    /// not after File 3 and at or before `ended_after`, is a caller bug, as
    /// a Layout with no seal marker entry is: an `Err`, never a finding
    /// about the tape.
    fn of(plan: &ConfirmPlan<'_>, fi_pos: u32, planned_seal: u32) -> Result<Self> {
        let ended_after = match plan.ended_after {
            None => planned_seal.checked_sub(1).ok_or_else(|| {
                TapectlError::Other("layout's seal_marker entry is at position 0".into())
            })?,
            Some(k) if k > fi_pos && k < planned_seal => k,
            Some(k) => {
                return Err(TapectlError::Other(format!(
                    "the confirm plan's ended_after = {k} is not a file between the front \
                     index (file {fi_pos}) and the planned seal (file {planned_seal})"
                )))
            }
        };
        if let Some(p) = plan.readback {
            if p <= fi_pos || p > ended_after {
                return Err(TapectlError::Other(format!(
                    "the confirm plan reads back file {p}, which is not a content file between \
                     the front index (file {fi_pos}) and ended_after = {ended_after}"
                )));
            }
        }
        Ok(Self {
            ended_after,
            readback: plan.readback,
        })
    }

    /// Where the seal is read: `ended_after + 1` — M on a full ending, K+1
    /// on a short one (§1.2 rule 6, a catalog reader that knows
    /// `ended_after`).
    fn seal_position(self) -> u32 {
        self.ended_after + 1
    }
}

/// What reading the seal marker (step 1, §5.1) found.
enum SealRead {
    /// The gate failed — absent, unreadable, unparseable, or a seal this
    /// tapectl must not read (ADR-0012 item 15). This mismatch is the walk's
    /// whole verdict; `files_checked` counts the seal itself when its bytes
    /// came back.
    Refused {
        files_checked: u32,
        mismatch: Mismatch,
    },
    /// A seal marker this tapectl can read, binding File 3 to this hash,
    /// and stating that the tape ended after `ended_after` (rule S2: every
    /// seal that parses states it).
    Bound {
        front_index_sha256: String,
        ended_after: Option<u64>,
    },
}

/// Step 1 (§5.1): read + parse the seal marker (the last file), at
/// `ended_after + 1` (#420: M on a full ending, K+1 on a short one). It is
/// parsed as TOML, so its true bytes are genuinely needed — small and
/// bounded, so buffering into a `Vec` here is correct (issue #86). Absent or
/// unparseable is the normal unsealed signal, never an Err.
fn read_seal<F>(ending: WalkEnding, read: &mut F) -> SealRead
where
    F: FnMut(u32, &mut dyn Write) -> Result<u64>,
{
    let seal_pos = ending.seal_position();
    let mut seal_bytes = Vec::new();
    if let Err(e) = read(
        seal_pos,
        &mut SmallSink {
            bytes: &mut seal_bytes,
        },
    ) {
        return SealRead::Refused {
            files_checked: 0,
            mismatch: Mismatch {
                position: seal_pos,
                kind: MismatchKind::SealUnreadable,
                expected: "seal marker present and readable".to_string(),
                actual: format!("read failed: {e}"),
            },
        };
    }
    let seal_str = String::from_utf8_lossy(&seal_bytes);
    let seal = match format::parse_seal_marker(&seal_str) {
        Ok(s) => s,
        Err(e) => {
            return SealRead::Refused {
                files_checked: 1,
                mismatch: Mismatch {
                    position: seal_pos,
                    kind: MismatchKind::SealUnreadable,
                    expected: "seal marker parses".to_string(),
                    actual: format!("parse failed: {e}"),
                },
            }
        }
    };
    // A seal this tapectl must not read (a feature it does not know,
    // ADR-0012 item 15) stops the walk as inconclusive — never a misread,
    // and never evidence against the medium.
    if let Some(why) = seal.refusal() {
        return SealRead::Refused {
            files_checked: 1,
            mismatch: Mismatch {
                position: seal_pos,
                kind: MismatchKind::SealUnreadable,
                expected: "a seal marker this tapectl can read".to_string(),
                actual: why,
            },
        };
    }
    // §1.2 rule 6 asks no `requires` entry of a seal before the planned
    // position on a Layout 3 tape (D1): one that parses keeps §5's rules,
    // and the walk compares the `ended_after` it states with the catalog's
    // (§6 step 3: a disagreement is inconclusive, never a quarantine).
    SealRead::Bound {
        ended_after: seal.effective_ended_after(),
        front_index_sha256: seal.front_index_sha256,
    }
}

/// Everything the walk reads and judges apart from the seal marker: steps
/// 2–4 less step 2's comparison with the seal, which needs the seal and is
/// [`judge`]'s.
struct FromIndex {
    /// Files read back in full, the seal not included.
    files_checked: u32,
    /// Of those, the content files that read back and matched their claim
    /// (and the resumed checkpoints that stand for them); File 3's own pass
    /// is [`judge`]'s, which holds the seal it must bind to.
    files_passed: u32,
    /// sha256 of File 3's true bytes, when they came back in full — what
    /// step 2 compares with the seal's binding.
    front_index_sha256: Option<String>,
    /// Every disagreement after step 2's, in walk order.
    mismatches: Vec<Mismatch>,
}

/// Steps 2–4 (§5.2–§5.4) without the seal: read File 3 (holding the files
/// ahead of it first, at the Integrity tier), hash it, parse it, run the
/// §2.5 self-consistency checks, diff it against the Layout, and at the
/// Integrity tier hash every content file against it. An `Err` only for a
/// signal between content files (issue #404).
fn walk_from_index<F>(
    layout: &Layout,
    plan: ConfirmPlan<'_>,
    fi_pos: u32,
    ending: WalkEnding,
    fi_true_len: usize,
    read: &mut F,
) -> Result<FromIndex>
where
    F: FnMut(u32, &mut dyn Write) -> Result<u64>,
{
    let tier = plan.tier;
    let mut mismatches: Vec<Mismatch> = Vec::new();
    let mut files_checked: u32 = 0;
    let mut files_passed: u32 = 0;
    // Issue #410: what an interrupted readback already read back clean.
    // Only a full readback skips anything (a navigable one reads no
    // content file at all).
    let resume = plan.resume.filter(|_| tier == Tier::Integrity);

    // Integrity only: read the files ahead of File 3 now, from BOT, so the
    // rest of the walk is one forward pass (issue #389). Held, not judged —
    // nothing here touches `mismatches` or `files_checked`; step 4 judges
    // them in the front index's order. A file `resume` lists is not read
    // here: if File 3 turns out to have changed, step 4 reads it then.
    let held = if tier == Tier::Integrity {
        hold_files_ahead_of_index(layout, fi_pos, resume, read)
    } else {
        HashMap::new()
    };

    // Step 2 (§5.2): hash File 3's TRUE bytes, for `judge` to compare with
    // the seal's binding. File 3 is also parsed as TOML in step 3 below, so
    // its true bytes are genuinely needed too — same bounded-size reasoning
    // as the seal marker (issue #86).
    let mut fi_bytes = Vec::new();
    if let Err(e) = read(
        fi_pos,
        &mut SmallSink {
            bytes: &mut fi_bytes,
        },
    ) {
        mismatches.push(Mismatch {
            position: fi_pos,
            kind: MismatchKind::FrontIndexUnreadable,
            expected: "front index present and readable".to_string(),
            actual: format!("read failed: {e}"),
        });
        return Ok(FromIndex {
            files_checked,
            files_passed,
            front_index_sha256: None,
            mismatches,
        });
    }
    files_checked += 1;
    if fi_true_len > fi_bytes.len() {
        mismatches.push(Mismatch {
            position: fi_pos,
            kind: MismatchKind::FrontIndexUnreadable,
            expected: format!("{fi_true_len} on-tape bytes"),
            actual: format!("only {} bytes read back", fi_bytes.len()),
        });
        return Ok(FromIndex {
            files_checked,
            files_passed,
            front_index_sha256: None,
            mismatches,
        });
    }
    let fi_true_bytes = &fi_bytes[..fi_true_len];
    let fi_hash = sha256_hex(fi_true_bytes);

    // Step 3 (§5.3): parse File 3, run the §2.5 self-consistency checks,
    // then diff every entry against the Layout = Navigable tier.
    let fi_str = String::from_utf8_lossy(fi_true_bytes);
    let parsed_fi = match format::parse_front_index(&fi_str) {
        Ok(v) => v,
        Err(e) => {
            mismatches.push(Mismatch {
                position: fi_pos,
                kind: MismatchKind::FrontIndexUnreadable,
                expected: "front index parses".to_string(),
                actual: format!("parse failed: {e}"),
            });
            return Ok(FromIndex {
                files_checked,
                files_passed,
                front_index_sha256: Some(fi_hash),
                mismatches,
            });
        }
    };

    for violation in format::validate_consistency(&parsed_fi) {
        mismatches.push(Mismatch {
            position: fi_pos,
            kind: MismatchKind::FrontIndexInconsistent,
            expected: "front index entries are self-consistent (§2.5)".to_string(),
            actual: violation.to_string(),
        });
    }

    for entry in &layout.entries {
        let position = entry.position as u32;
        let Some(claim) = parsed_fi.iter().find(|p| p.position == entry.position) else {
            mismatches.push(Mismatch {
                position,
                kind: MismatchKind::NavigationDisagreement,
                expected: format!("front index lists position {}", entry.position),
                actual: "missing from front index".to_string(),
            });
            continue;
        };
        if claim.type_label != entry.kind.type_label() {
            mismatches.push(Mismatch {
                position,
                kind: MismatchKind::NavigationDisagreement,
                expected: entry.kind.type_label().to_string(),
                actual: claim.type_label.clone(),
            });
        }
        // Both File 3's own entry and the seal marker's entry may
        // legitimately omit size_bytes (self-reference / not-yet-known at
        // File-3-build-time — an exclusion rule that may evolve; this diff
        // only flags an outright disagreement, never a bare omission on
        // either side).
        if let (Some(a), Some(b)) = (claim.size_bytes, entry.size_bytes) {
            if a != b {
                mismatches.push(Mismatch {
                    position,
                    kind: MismatchKind::NavigationDisagreement,
                    expected: format!("size_bytes {b}"),
                    actual: format!("size_bytes {a}"),
                });
            }
        }
    }

    if tier == Tier::Navigable {
        // #420 (§5.2 W9, §6; ADR-0012 item 114): after the drive's early
        // warning, the entry written past it is read back under every tier.
        // Here it is the one content file the navigable tier hashes; File 3
        // and the seal are read anyway. Never read on a resume's word: this
        // tier honours none.
        if let Some(p) = ending.readback {
            match parsed_fi.iter().find(|c| c.position as u32 == p) {
                Some(claim) => {
                    let disputed = mismatches.iter().any(|m| m.position == p);
                    if read_back_claim(claim, None, read, &mut files_checked, &mut mismatches)
                        .is_some()
                        && !disputed
                    {
                        files_passed += 1;
                    }
                }
                // The Layout diff above reports a Layout position File 3
                // does not list; say it here only if nothing named it.
                None if !mismatches.iter().any(|m| m.position == p) => mismatches.push(Mismatch {
                    position: p,
                    kind: MismatchKind::NavigationDisagreement,
                    expected: format!(
                        "front index lists position {p}, the file written past the \
                             early warning"
                    ),
                    actual: "missing from front index".to_string(),
                }),
                None => {}
            }
        }
        return Ok(FromIndex {
            files_checked,
            files_passed,
            front_index_sha256: Some(fi_hash),
            mismatches,
        });
    }

    // Issue #410: `resume`'s checkpoints stand only for the front index
    // they were taken against, so they are honoured only when File 3's
    // bytes hash to that again. The seal, judged in `judge` whatever
    // happens here, then binds the same claims the skipped files matched.
    let resume = resume.filter(|r| r.front_index_sha256 == fi_hash);
    let passed = |position: u32, sha256: &str| {
        if let Some(on_passed) = plan.on_passed {
            on_passed(Checkpoint {
                position,
                sha256,
                front_index_sha256: &fi_hash,
            });
        }
    };

    // Step 4 (§5.4, Integrity tier only): every file at or before
    // `ended_after` except File 3, truncated to the front index's claimed
    // size, hashed and compared to the front index's sha256_encrypted. The
    // seal marker is after `ended_after`, and so on a short tape (#420) is
    // every position File 3 plans past it: not on this tape, never read
    // (§5.1 R3), and its claims compared with nothing.
    for claim in &parsed_fi {
        let position = claim.position as u32;
        if position == fi_pos || position > ending.ended_after {
            continue;
        }
        // Issue #410: read back clean by the readback this one continues,
        // against this same claim — counted, reported again under this
        // walk (so a second interruption keeps it), and not read. Except the
        // entry written past the early warning (#420, ADR-0012 item 114):
        // that one is read back on every confirm, whatever an earlier
        // readback found.
        if let (Some(r), Some(want), Some(_), false) = (
            resume,
            claim.sha256_encrypted.as_deref(),
            claim.size_bytes,
            ending.readback == Some(position),
        ) {
            if r.passed.get(&position).map(String::as_str) == Some(want) {
                files_checked += 1;
                // Review 15 delta w1-tape-3 (= w2-core-3), as the fresh read
                // below: a position the Layout diff disputes is a failed
                // file only, and its checkpoint is not recorded again.
                if !mismatches.iter().any(|m| m.position == position) {
                    files_passed += 1;
                    passed(position, want);
                }
                continue;
            }
        }
        // Issue #404: the readback is hours on a full cartridge, so a
        // signal stops it between files. An `Err`, never a mismatch: a stop
        // says nothing about the medium. Confirm's caller leaves the
        // session for `volume resume`; verify reports inconclusive.
        crate::signal::check(|| {
            format!(
                "stopped reading the tape back before file {position} ({files_checked} files \
                 checked besides the seal)"
            )
        })?;
        // Review 15 #44 (its residual): a file the Layout diff above already disputes
        // is a failed file whatever its hash says, never also a pass.
        let disputed = mismatches.iter().any(|m| m.position == position);
        if let Some(want) = read_back_claim(
            claim,
            held.get(&position),
            read,
            &mut files_checked,
            &mut mismatches,
        ) {
            if !disputed {
                // Issue #410: a checkpoint, as the walk goes — what lets an
                // interrupted readback be continued rather than redone.
                files_passed += 1;
                passed(position, want);
            }
        }
    }

    Ok(FromIndex {
        files_checked,
        files_passed,
        front_index_sha256: Some(fi_hash),
        mismatches,
    })
}

/// Step 4's check of one content file (§5.4): read it — or take it from
/// `held`, the pass ahead of File 3 — truncated to the front index's claimed
/// size, hash it, and compare with the claim's `sha256_encrypted`. Every
/// disagreement goes to `mismatches`, and a file whose bytes came back counts
/// in `files_checked`. Returns the claim's hash when the file read back
/// clean. Shared by step 4 and the navigable tier's readback past the early
/// warning (#420), so both judge a file by the same rules.
fn read_back_claim<'c, F>(
    claim: &'c format::ParsedIndexEntry,
    held: Option<&Held>,
    read: &mut F,
    files_checked: &mut u32,
    mismatches: &mut Vec<Mismatch>,
) -> Option<&'c str>
where
    F: FnMut(u32, &mut dyn Write) -> Result<u64>,
{
    let position = claim.position as u32;
    let (Some(want_hash), Some(want_size)) = (&claim.sha256_encrypted, claim.size_bytes) else {
        mismatches.push(Mismatch {
            position,
            kind: MismatchKind::NavigationDisagreement,
            expected: "front index carries size_bytes + sha256_encrypted".to_string(),
            actual: "one or both missing for a content file".to_string(),
        });
        return None;
    };

    // Content files are only ever hashed, never otherwise inspected —
    // so unlike the seal marker/front index, this never buffers the file.
    // `TruncatingWriter` trims to `want_size` (the front index's claimed
    // true length) as bytes arrive, wrapping a `HashingWriter` that
    // discards into `io::sink()` — the same composition
    // `restore.rs::restore_one_slice_inner` uses for its ciphertext pass,
    // just with a sink that has no use for the bytes themselves (issue #86).
    let mut sink = TruncatingWriter::new(HashingWriter::new(io::sink()), want_size);
    // A file held from the pass ahead of File 3 is fed through the
    // identical sink, as `MemStore::read_file` would feed it.
    let read_result = match held {
        Some(Held::Bytes { bytes, read }) => sink
            .write_all(bytes)
            .map(|()| *read)
            .map_err(|e| TapectlError::Other(format!("sink write: {e}")).to_string()),
        Some(Held::Failed(e)) => Err(e.clone()),
        None => read(position, &mut sink).map_err(|e| e.to_string()),
    };
    let hashing = sink.into_inner();

    let n_read = match read_result {
        Ok(n) => n,
        Err(e) => {
            // Issue #239: a raw I/O or transport error. NOT a hash
            // disagreement — no hash was ever computed — so it is not
            // `ContentHashMismatch` and does not quarantine.
            mismatches.push(Mismatch {
                position,
                kind: MismatchKind::ContentUnreadable,
                expected: "file readable".to_string(),
                actual: format!("read failed: {e}"),
            });
            return None;
        }
    };
    *files_checked += 1;

    if want_size > n_read {
        // Issue #239: a short read. Ambiguous between a truncated write
        // and a drive giving up early, and the count alone cannot
        // separate them, so it takes the same side
        // `FrontIndexUnreadable` already takes for the identical event
        // one position over.
        mismatches.push(Mismatch {
            position,
            kind: MismatchKind::ContentUnreadable,
            expected: format!("{want_size} on-tape bytes"),
            actual: format!("only {n_read} bytes read back"),
        });
        return None;
    }
    let actual_hash = hashing.finalize_hex();
    if &actual_hash != want_hash {
        mismatches.push(Mismatch {
            position,
            kind: MismatchKind::ContentHashMismatch,
            expected: want_hash.clone(),
            actual: actual_hash,
        });
        return None;
    }
    Some(want_hash)
}

/// The verdict, in §5's order whatever order the files were read in: the
/// seal's gate first — a refused seal is the whole verdict, and anything
/// read after it is discarded — then step 2's binding (File 3's hash
/// against the seal's), then step 3's (1.6.0) check that the seal ended
/// where the catalog says (#420), then everything else in walk order.
fn judge(tier: Tier, fi_pos: u32, ending: WalkEnding, seal: SealRead, rest: FromIndex) -> Evidence {
    match seal {
        SealRead::Refused {
            files_checked,
            mismatch,
        } => Evidence {
            tier,
            files_checked,
            files_passed: 0,
            mismatches: vec![mismatch],
        },
        SealRead::Bound {
            front_index_sha256,
            ended_after,
        } => {
            let mut mismatches = Vec::with_capacity(rest.mismatches.len() + 2);
            // Review 15 #44: File 3 passes when it read back, binds to the
            // seal, and nothing found it at fault; the seal passes when it
            // states where the catalog says the tape ended.
            let mut files_passed = rest.files_passed;
            if let Some(fi_hash) = &rest.front_index_sha256 {
                if *fi_hash == front_index_sha256
                    && !rest.mismatches.iter().any(|m| m.position == fi_pos)
                {
                    files_passed += 1;
                }
            }
            if ended_after == Some(u64::from(ending.ended_after)) {
                files_passed += 1;
            }
            if let Some(fi_hash) = rest.front_index_sha256 {
                if fi_hash != front_index_sha256 {
                    // Divergence is quarantine-grade (§2.5), but the walk
                    // continued so one confirm call surfaces every
                    // disagreement rather than stopping at the first
                    // (report, not fail-fast).
                    mismatches.push(Mismatch {
                        position: fi_pos,
                        kind: MismatchKind::FrontIndexDivergesFromSeal,
                        expected: front_index_sha256,
                        actual: fi_hash,
                    });
                }
            }
            // §5 step 3 (1.6.0, #420): the seal's `ended_after` is the
            // catalog's — K on a short ending, M-1 on a full one, both
            // directions. Inconclusive, never a quarantine
            // (`MismatchKind::EndedAfterDisagrees`).
            if ended_after != Some(u64::from(ending.ended_after)) {
                mismatches.push(Mismatch {
                    position: ending.seal_position(),
                    kind: MismatchKind::EndedAfterDisagrees,
                    expected: format!(
                        "ended_after = {}, where the catalog says the tape ended",
                        ending.ended_after
                    ),
                    actual: match ended_after {
                        Some(k) => format!("ended_after = {k}"),
                        None => "no ended_after".to_string(),
                    },
                });
            }
            mismatches.extend(rest.mismatches);
            Evidence {
                tier,
                files_checked: 1 + rest.files_checked,
                files_passed,
                mismatches,
            }
        }
    }
}

/// The most on-tape bytes `chain_walk` will hold for one file ahead of
/// File 3. Those are the generated front-zone files (ID thunk, system
/// guide, RESTORE.sh): a few kilobytes each, one 512 KiB block apiece on
/// tape. The cap only bounds memory against a Layout or tape that claims
/// otherwise; a file over it is read in step 4 instead, which costs a
/// rewind and changes no verdict.
const AHEAD_OF_INDEX_CAP: u64 = 16 * 1024 * 1024;

/// One file read ahead of File 3, kept for step 4 of the chain walk.
enum Held {
    /// Its on-tape (padded) bytes, as `read` delivered them, and the byte
    /// count `read` returned.
    Bytes { bytes: Vec<u8>, read: u64 },
    /// The read failed; the error, as step 4 would have reported it.
    Failed(String),
}

/// Read the Layout's files ahead of File 3, in position order, into memory
/// for [`chain_walk`]'s step 4 (issue #389). A file the Layout gives no size
/// for, or one over [`AHEAD_OF_INDEX_CAP`], is skipped (step 4 reads it); so
/// is one that turns out larger on tape than the cap, and one `resume` says
/// was read back clean already (issue #410: step 4 skips it, or reads it
/// itself if File 3 has changed since).
fn hold_files_ahead_of_index<F>(
    layout: &Layout,
    fi_pos: u32,
    resume: Option<&Checkpoints>,
    read: &mut F,
) -> HashMap<u32, Held>
where
    F: FnMut(u32, &mut dyn Write) -> Result<u64>,
{
    let block = layout.block_size.max(1);
    let mut ahead: Vec<u32> = layout
        .entries
        .iter()
        .filter(|e| (e.position as u32) < fi_pos)
        .filter(|e| !matches!(e.kind, ZoneKind::FrontIndex | ZoneKind::SealMarker))
        .filter(|e| !resume.is_some_and(|r| r.passed.contains_key(&(e.position as u32))))
        .filter(|e| {
            e.size_bytes
                .is_some_and(|n| pad_to_blocks(n, block) <= AHEAD_OF_INDEX_CAP)
        })
        .map(|e| e.position as u32)
        .collect();
    ahead.sort_unstable();
    ahead.dedup();

    let mut held = HashMap::new();
    for position in ahead {
        let mut buf = CappedBuffer::default();
        match read(position, &mut buf) {
            Ok(_) if buf.overflowed => {}
            Ok(n) => {
                held.insert(
                    position,
                    Held::Bytes {
                        bytes: buf.bytes,
                        read: n,
                    },
                );
            }
            Err(e) => {
                held.insert(position, Held::Failed(e.to_string()));
            }
        }
    }
    held
}

/// A `Write` that keeps up to [`AHEAD_OF_INDEX_CAP`] bytes and, past that,
/// drops everything and says so — while still accepting every write, so the
/// read under it runs to its filemark and leaves the head where a whole
/// read would.
#[derive(Default)]
struct CappedBuffer {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl Write for CappedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.overflowed {
            if (self.bytes.len() + buf.len()) as u64 > AHEAD_OF_INDEX_CAP {
                self.overflowed = true;
                self.bytes = Vec::new();
            } else {
                self.bytes.extend_from_slice(buf);
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// The st operations [`TapeStore`] issues — the seam its file cursor is
/// tested through (issue #389). [`TapeDevice`] in production; the unit tests'
/// in-memory tape (`crate::tape::fake`) otherwise, so the repositioning code
/// under test is the real one, not a description of it. Nothing here moves
/// the tape backwards except `rewind`.
pub(crate) trait TapeOps: Send {
    /// The block size the device reads and writes (0: variable-block mode)
    /// — the size of one buffer in [`TapeStore`]'s read pipeline (#390).
    fn block_size(&self) -> usize;
    fn rewind(&self) -> Result<()>;
    fn forward_space_file(&self, count: i32) -> Result<()>;
    /// st's own count of where the head is (`MTIOCGET`). Moves no tape.
    fn position(&self) -> Result<TapePosition>;
    fn write_stream(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64>;
    fn read_file_streaming(&mut self, sink: &mut dyn Write) -> Result<(u64, ReadEnd)>;
    fn read_file_head(&mut self, max_bytes: u64, sink: &mut dyn Write) -> Result<(u64, ReadEnd)>;
    /// The st LONG erase from the head onward (`MTERASE`, count 1): what
    /// `cartridge erase --long` asks for (ADR-0012 2026-10-12 item 52).
    fn erase_long(&mut self) -> Result<()>;
    /// The early warning, once a block write of this device was refused
    /// (#420): [`Store::early_warning`]'s answer, sticky for the device's
    /// life.
    fn early_warning(&self) -> Option<EarlyWarning>;
    /// [`Store::protection`]'s answer (#388).
    fn protection(&self) -> Protection;
    /// [`Store::logical_position`]'s answer (#388, item 174): while the page
    /// is armed, READ POSITION's short form on the drive's sg node, through
    /// the page control (st's `MTIOCPOS` only unarmed). Moves no tape.
    fn logical_position(&self) -> Result<Option<u64>>;
    /// [`Store::arm_read_check`]'s answer (#388, item 175).
    fn arm_read_check(&mut self) -> Result<bool>;
}

impl TapeOps for TapeDevice {
    fn early_warning(&self) -> Option<EarlyWarning> {
        TapeDevice::early_warning(self)
    }
    fn protection(&self) -> Protection {
        TapeDevice::protection(self)
    }
    fn logical_position(&self) -> Result<Option<u64>> {
        TapeDevice::logical_position(self).map(Some)
    }
    fn arm_read_check(&mut self) -> Result<bool> {
        TapeDevice::arm_read_check(self)
    }
    fn block_size(&self) -> usize {
        TapeDevice::block_size(self)
    }
    fn rewind(&self) -> Result<()> {
        TapeDevice::rewind(self)
    }
    fn forward_space_file(&self, count: i32) -> Result<()> {
        TapeDevice::forward_space_file(self, count)
    }
    fn position(&self) -> Result<TapePosition> {
        TapeDevice::get_position(self)
    }
    fn write_stream(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64> {
        TapeDevice::write_stream(self, src, len, sync)
    }
    fn read_file_streaming(&mut self, sink: &mut dyn Write) -> Result<(u64, ReadEnd)> {
        TapeDevice::read_file_streaming(self, sink)
    }
    fn read_file_head(&mut self, max_bytes: u64, sink: &mut dyn Write) -> Result<(u64, ReadEnd)> {
        TapeDevice::read_file_head(self, max_bytes, sink)
    }
    fn erase_long(&mut self) -> Result<()> {
        TapeDevice::erase_long(self)
    }
}

/// Where [`TapeStore`] believes the head is, counted in tape files
/// (issue #389).
///
/// Until 1.0.5 every read rewound to BOT and spaced forward `position`
/// filemarks, so a full-tape confirm or verify paid one rewind and one
/// locate per file — about 154 on a full LTO-6, roughly five hours of
/// L6-0001's ten-hour confirm. The cursor lets a read that is already at its
/// file, or ahead of the head, move only forward.
///
/// It is only ever an optimisation over that old rewind: anything that
/// leaves the head somewhere not known for certain sets [`Self::Unknown`],
/// and the next read rewinds exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileCursor {
    /// Not known — after any error, a write, or a read whose end is
    /// ambiguous. The next read rewinds.
    Unknown,
    /// At the start of tape file `n`: nothing of it read yet.
    AtStart(u32),
    /// Inside tape file `n`, before its filemark — where a
    /// [`Store::read_file_head`] that stopped early leaves it. Spacing
    /// forward `k` filemarks from anywhere inside `n` lands at the start of
    /// `n + k`, just as from its start; only re-reading `n` needs a rewind.
    Within(u32),
}

/// The motion a read at some position needs, given the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    /// Already at the start of the file.
    Stay,
    /// Space forward this many filemarks.
    Forward(u32),
    /// Rewind, then space forward this many filemarks.
    FromBot(u32),
}

impl FileCursor {
    fn plan(self, target: u32) -> Move {
        match self {
            FileCursor::AtStart(n) if n == target => Move::Stay,
            FileCursor::AtStart(n) | FileCursor::Within(n) if target > n => {
                Move::Forward(target - n)
            }
            _ => Move::FromBot(target),
        }
    }

    /// Whether st's own count agrees with this cursor. `mt_fileno` is
    /// maintained by the st driver from what the drive reports, independently
    /// of tapectl's arithmetic, and `-1` when st has lost track.
    fn agrees_with(self, st: TapePosition) -> bool {
        match self {
            FileCursor::Unknown => false,
            FileCursor::AtStart(n) => st.file_number == n as i32 && st.block_number == 0,
            FileCursor::Within(n) => st.file_number == n as i32,
        }
    }

    /// The cursor in words, for the session log.
    fn describe(self) -> String {
        match self {
            FileCursor::Unknown => "unknown".to_string(),
            FileCursor::AtStart(n) => format!("start of file {n}"),
            FileCursor::Within(n) => format!("inside file {n}"),
        }
    }

    /// Where a read of the file at `position` left the head. Only a read
    /// that delivered bytes and then crossed the filemark is certain to be
    /// at the next file: a read that returns nothing at all is either a
    /// filemark-only file or end of data (issue #327: st returns 0 for
    /// both), and the two leave the head in different places.
    fn after_read(position: u32, read: &Result<(u64, ReadEnd)>) -> Self {
        match read {
            Ok((n, ReadEnd::Filemark)) if *n > 0 => FileCursor::AtStart(position.saturating_add(1)),
            Ok((_, ReadEnd::Stopped)) => FileCursor::Within(position),
            _ => FileCursor::Unknown,
        }
    }
}

/// LTO tape via the kernel st driver (fixed 512KB blocks).
///
/// Tracks which tape file the head is at ([`FileCursor`], issue #389) and
/// repositions only when a read needs it: not at all when the head is
/// already at the file, a relative forward space when the file is ahead,
/// and the old rewind-plus-space when it is behind or the position is not
/// known. Before trusting the cursor it checks st's own count (`MTIOCGET`),
/// and repositions from BOT if the two disagree.
pub struct TapeStore {
    dev: CountedOps,
    usable_bytes: u64,
    cursor: FileCursor,
    /// The read pipeline's buffers (issue #390): [`pipeline::QUEUE_BYTES`]
    /// of tape blocks, allocated as a read first fills the queue and reused
    /// by every read after it.
    pool: BufferPool,
}

/// The st commands a [`TapeStore`] has issued since it opened, counted by
/// the store itself (issue #416 item 12), so a test on a real st device can
/// hold them to the kernel's own count: every command st issues that is not
/// a READ or a WRITE adds one to `/sys/class/scsi_tape/<node>/stats/other_cnt`
/// ([`crate::tape::st_stats`]). Never recorded anywhere.
///
/// The open's own commands (its rewind, block size and compression) are
/// before the count starts. Logical Block Protection's are not counted
/// either (#388): the page commands go to the sg node, never st; the probe
/// read and the wire block size are the open's; the close sequence is the
/// close's; and the READ POSITION a write session asks for after a refused
/// write (item 174) is only ever on that error path. A rewind or a space is counted when issued,
/// whether or not it succeeded, since st counts the command either way; a
/// write's filemark is counted when the write succeeded, since a write that
/// failed may have stopped before issuing it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Motions {
    pub rewinds: u64,
    /// Forward spaces over filemarks, each one command whatever its count.
    pub spaces: u64,
    pub filemarks: u64,
    /// `MTIOCGET` readings of st's position: answered by the driver, no
    /// SCSI command, so not in [`Self::commands`].
    pub status_reads: u64,
}

impl Motions {
    /// The SCSI commands these are: what `other_cnt` should have counted.
    pub fn commands(&self) -> u64 {
        self.rewinds + self.spaces + self.filemarks
    }
}

/// [`TapeOps`] with every command counted into [`Motions`].
struct CountedOps {
    inner: Box<dyn TapeOps>,
    counts: std::cell::Cell<Motions>,
}

impl CountedOps {
    fn count(&self, f: impl FnOnce(&mut Motions)) {
        let mut m = self.counts.get();
        f(&mut m);
        self.counts.set(m);
    }
}

impl TapeOps for CountedOps {
    fn block_size(&self) -> usize {
        self.inner.block_size()
    }
    fn rewind(&self) -> Result<()> {
        self.count(|m| m.rewinds += 1);
        self.inner.rewind()
    }
    fn forward_space_file(&self, count: i32) -> Result<()> {
        self.count(|m| m.spaces += 1);
        self.inner.forward_space_file(count)
    }
    fn position(&self) -> Result<TapePosition> {
        self.count(|m| m.status_reads += 1);
        self.inner.position()
    }
    fn write_stream(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64> {
        let written = self.inner.write_stream(src, len, sync);
        if written.is_ok() {
            self.count(|m| m.filemarks += 1);
        }
        written
    }
    fn read_file_streaming(&mut self, sink: &mut dyn Write) -> Result<(u64, ReadEnd)> {
        self.inner.read_file_streaming(sink)
    }
    fn read_file_head(&mut self, max_bytes: u64, sink: &mut dyn Write) -> Result<(u64, ReadEnd)> {
        self.inner.read_file_head(max_bytes, sink)
    }
    fn erase_long(&mut self) -> Result<()> {
        self.inner.erase_long()
    }
    fn early_warning(&self) -> Option<EarlyWarning> {
        self.inner.early_warning()
    }
    fn protection(&self) -> Protection {
        self.inner.protection()
    }
    fn logical_position(&self) -> Result<Option<u64>> {
        self.inner.logical_position()
    }
    fn arm_read_check(&mut self) -> Result<bool> {
        self.inner.arm_read_check()
    }
}

/// How much `TapeDevice` reads at a time in variable-block mode — its
/// `read_file_streaming`'s own figure, so a pipeline buffer is one read.
const VARIABLE_BLOCK_READ: usize = 1024 * 1024;

/// The test hook's environment variable (#420): a write store that acts as st
/// does past a drive's early warning, below a medium's real end.
pub const TEST_EARLY_WARNING_AT: &str = "TAPECTL_TEST_EARLY_WARNING_AT";

/// The ONE place `TAPECTL_TEST_EARLY_WARNING_AT` is read (#420), by
/// [`TapeStore::open`], the write store's open; a read-only open never
/// writes, so it never asks. `None` when unset; a value that is not a plain
/// decimal byte count is an error, so a mistyped hook fails the open instead
/// of writing as if it were unset.
///
/// **What it does.** Once the store has written that many bytes since it
/// opened, its block writes are answered as st answers them past a real
/// early warning (`volume-format-v3.md` §5.2 W1; [`MediumEnd`], the model the
/// test doubles share): the block that reaches the figure is written and
/// arms a refusal, the next block write is refused with ENOSPC at once
/// without reaching the drive, and so on, one refusal after each block
/// accepted, a filemark disarming. The refusals go through the device's one
/// retry (`tape::ioctl::write_block_retrying`), so the session meets them
/// exactly as it meets a real warning, and seals short (§5.2 W4). It is how
/// the mhvtl gate runs the reader side of a short tape over real st: mhvtl's
/// own medium accepts writes past its capacity and loses them instead of
/// refusing (`docs/lto6-validation-checklist.md`).
///
/// **Why it is safe in a production build** (a runtime check, as
/// `TAPECTL_TEST_PAUSE_AFTER_PLAN` is: `#[cfg(test)]` reaches neither the
/// gate's binary nor an integration test's library, the #87 finding):
/// - it only refuses: every block still reaches the drive whole, once, in
///   order, through the same `write(2)`. No byte, filemark or position on the
///   tape differs from a write without it, and nothing is skipped;
/// - its worst outcome on a real drive is a tape that seals short earlier
///   than it had to, which is a valid tape: every whole unit on it counts,
///   the cut units stay staged for the next cartridge (ADR-0012 item 112),
///   and the warning is recorded in the catalog's `write_early_warning`
///   event. A figure before the first data slice aborts the session
///   (W6), leaving the tape unsealed and the staging as it was;
/// - it is loud: [`TapeStore::open`] prints it on stderr, in the tracing
///   output and in the session log before the first byte is written, and
///   the device's journal names the first refusal as the hook's.
fn test_early_warning_at_from_env() -> Option<std::result::Result<u64, String>> {
    let raw = crate::test_hook::read(TEST_EARLY_WARNING_AT)?;
    Some(parse_test_early_warning_at(&raw.to_string_lossy()))
}

/// The hook's value: a plain decimal byte count (no suffix, no sign).
fn parse_test_early_warning_at(raw: &str) -> std::result::Result<u64, String> {
    let digits = raw.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{TEST_EARLY_WARNING_AT}={raw:?} is not a byte count: give the bytes the write \
             store accepts before it acts as past a drive's early warning, in plain decimal \
             digits, or unset it"
        ));
    }
    digits.parse::<u64>().map_err(|e| {
        format!("{TEST_EARLY_WARNING_AT}={raw:?} is not a byte count this tapectl reads: {e}")
    })
}

/// What [`TapeStore::open`] says when the hook is set, one line per entry.
fn test_early_warning_announcement(device: &str, at: u64) -> Vec<String> {
    vec![
        format!(
            "warning: {TEST_EARLY_WARNING_AT}={at} is set: the write store on {device} acts as \
             st does past a drive's early warning once {at} bytes are written since it opened \
             (each later block write is refused once with ENOSPC and retried)."
        ),
        "warning: this is a TEST hook. It changes no byte the drive writes, but the tape it \
         writes ends with a short seal where the hook says, not where the medium does. Never \
         set it for a real write."
            .to_string(),
    ]
}

/// The test hook's environment variable (#388, F5): a write store whose
/// listed block writes since it opened (`n1[,n2…]`) go to the drive with one
/// bit of their Logical Block Protection CRC flipped.
pub const TEST_LBP_CORRUPT_BLOCK: &str = "TAPECTL_TEST_LBP_CORRUPT_BLOCK";

/// The ONE place `TAPECTL_TEST_LBP_CORRUPT_BLOCK` is read (#388, F5), by
/// [`TapeStore::open`], the write store's open. `None` when unset.
///
/// **What it does.** Each listed block write since the store opened (from
/// 1, comma-separated: `n` or `n1,n2,…`) goes to the drive with one bit of
/// its CRC flipped (`TapeDevice::fake_lbp_corrupt_blocks`), so the drive
/// refuses it exactly as it refuses a block damaged between tapectl and the
/// drive, and the write session meets the refusal as it meets a real one
/// (ADR-0012 item 174: one retry, then `interrupted`). Every block sent
/// counts, re-sent ones too ([`crate::tape::lbp::CorruptBlocks`]), so a
/// second number can land inside the retry and provoke the second refusal.
/// How the gate and the real-drive acceptance provoke a refusal.
///
/// **Why it is safe in a production build** (a runtime check, as
/// [`TEST_EARLY_WARNING_AT`] is):
/// - it changes no byte of the data: only the CRC, which the drive checks and
///   never writes to the medium, so a refused block never lands, and the
///   retry sends the same bytes with their true CRC;
/// - it is refused, with the open failing, when the open could not arm LBP:
///   a hook with no drive to check it would pass vacuously;
/// - it is loud: the open prints it on stderr, once, and in the session log
///   before the first byte is written.
fn test_lbp_corrupt_block_from_env() -> Option<String> {
    crate::test_hook::read(TEST_LBP_CORRUPT_BLOCK).map(|raw| raw.to_string_lossy().into_owned())
}

/// What [`lbp_corrupt_hook`] gives an open the hook applies to: the block
/// writes to corrupt, and the lines that announce it.
type CorruptHook = (Vec<u64>, Vec<String>);

/// The hook's decision for one open (#388, F5): `raw` is its value, if set,
/// and `protection` what the open decided. `Ok(None)` unset; the block
/// numbers and the lines to announce when it applies; an error when the
/// value is not a list of block counts from 1, or the open is not
/// write-armed.
fn lbp_corrupt_hook(
    raw: Option<&str>,
    protection: &Protection,
    device: &str,
) -> std::result::Result<Option<CorruptHook>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let blocks = raw
        .split(',')
        .map(|part| {
            let digits = part.trim();
            (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .then(|| digits.parse::<u64>().ok())
                .flatten()
                .filter(|n| *n >= 1)
        })
        .collect::<Option<Vec<u64>>>()
        .ok_or_else(|| {
            format!(
                "{TEST_LBP_CORRUPT_BLOCK}={raw:?} is not a list of block numbers: give the \
                 block writes, counted from 1 since the drive opened (re-sent blocks too), \
                 whose CRC the test hook corrupts, in plain decimal digits separated by \
                 commas, or unset it"
            )
        })?;
    let n = blocks
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if !protection.writes_checked() {
        let why = match protection {
            Protection::Unavailable(reason) => reason.clone(),
            _ => "this open does not arm it".to_string(),
        };
        return Err(format!(
            "{TEST_LBP_CORRUPT_BLOCK}={n} is set, but Logical Block Protection is not armed on \
             {device} ({why}): no drive would check the corrupted CRC, so the hook would test \
             nothing. Refusing to write; unset it, or run where LBP arms"
        ));
    }
    Ok(Some((
        blocks,
        vec![
            format!(
                "warning: {TEST_LBP_CORRUPT_BLOCK}={n} is set: block write(s) {n} since {device} \
                 opened go to the drive with one bit of their Logical Block Protection CRC \
                 flipped, so the drive refuses each. Every block sent counts, re-sent ones too."
            ),
            "warning: this is a TEST hook. It changes no byte of the data, but it makes the \
             drive refuse a write, which the session retries once. Never set it for a real \
             write."
                .to_string(),
        ],
    )))
}

/// How a command opens the drive (issue #407).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// `O_RDONLY`, and nothing set on the drive: every path that only reads —
    /// restore, identify, rebuild, `volume verify`, and a `volume resume`
    /// whose seal is recorded. A cartridge with its write-protect tab set,
    /// the right way to shelve a sealed tape, opens this way.
    ReadOnly,
    /// `O_RDWR`, then hardware compression off: the paths that write. The st
    /// driver refuses this open on a write-protected cartridge (EROFS).
    ReadWrite,
}

impl TapeStore {
    /// Open the drive and rewind to BOT, ready to write File 0. Hardware
    /// compression is disabled best-effort (encrypted data is incompressible;
    /// §2.8) — a drive that rejects the op is only logged, not failed.
    /// `usable_bytes` is the pre-flight capacity oracle's answer (nominal
    /// capacity × the configured usable-capacity factor); the caller
    /// computes it, since only the caller has the config in scope.
    ///
    /// `TAPECTL_TEST_EARLY_WARNING_AT=<bytes>` (#420) is read here, and only
    /// here: see [`test_early_warning_at_from_env`].
    pub fn open(device: &str, block_size: usize, usable_bytes: u64) -> Result<Self> {
        #[cfg(test)]
        if let Some(store) = injected::open(OpenMode::ReadWrite, usable_bytes) {
            return store;
        }
        let mut dev = TapeDevice::open(device, block_size)?;
        // #388, F5: refused unless the open armed LBP for writes; the device
        // drops (and clears the page) on the way out.
        let corrupt = lbp_corrupt_hook(
            test_lbp_corrupt_block_from_env().as_deref(),
            &dev.protection(),
            device,
        )
        .map_err(TapectlError::Other)?;
        if let Some((blocks, lines)) = corrupt {
            // Once on stderr and once in the session log (#388), never also
            // a tracing event, which main prints and tees a second time.
            for line in lines {
                crate::progress::say(&line);
            }
            dev.fake_lbp_corrupt_blocks(&blocks);
        }
        if let Some(at) = test_early_warning_at_from_env() {
            let at = at.map_err(TapectlError::Other)?;
            // Once on stderr and once in the session log (#388), never also
            // a tracing event, which main prints and tees a second time.
            for line in test_early_warning_announcement(device, at) {
                crate::progress::say(&line);
            }
            dev.fake_early_warning_at(at);
        }
        dev.rewind()?;
        if let Err(e) = dev.disable_compression() {
            tracing::warn!(err = %e, "could not disable hardware compression (continuing)");
        }
        Ok(Self::at_bot(Box::new(dev), usable_bytes))
    }

    /// Open the drive read-only, rewound to BOT — for the read paths
    /// (restore, verify, read-slices, rebuild), which only ever call
    /// `read_file`/`read_file_head` (issue #85 migrated the restore read
    /// seam onto this trait). Unlike [`Self::open`], this does not touch
    /// hardware compression (a write-time-only concern) and reports zero
    /// usable capacity, since nothing on a read path ever calls
    /// `capacity()`.
    pub fn open_read(device: &str, block_size: usize) -> Result<Self> {
        #[cfg(test)]
        if let Some(store) = injected::open(OpenMode::ReadOnly, 0) {
            return store;
        }
        let dev = TapeDevice::open_read(device, block_size)?;
        dev.rewind()?;
        Ok(Self::at_bot(Box::new(dev), 0))
    }

    /// [`Self::open_read`] or [`Self::open`], by `mode` — for the one path
    /// that decides at run time (`volume resume`: read-only when the volume's
    /// seal is recorded, so resuming can only re-enter `confirm`, issue
    /// #407). `usable_bytes` is used only by a [`OpenMode::ReadWrite`] open.
    pub fn open_as(
        device: &str,
        block_size: usize,
        mode: OpenMode,
        usable_bytes: u64,
    ) -> Result<Self> {
        match mode {
            OpenMode::ReadOnly => Self::open_read(device, block_size),
            OpenMode::ReadWrite => Self::open(device, block_size, usable_bytes),
        }
    }

    /// A store over a device the caller has just rewound.
    fn at_bot(dev: Box<dyn TapeOps>, usable_bytes: u64) -> Self {
        let chunk = match dev.block_size() {
            0 => VARIABLE_BLOCK_READ,
            n => n,
        };
        Self {
            dev: CountedOps {
                inner: dev,
                counts: Default::default(),
            },
            usable_bytes,
            cursor: FileCursor::AtStart(0),
            pool: BufferPool::with_queue_bytes(chunk, pipeline::QUEUE_BYTES),
        }
    }

    /// A store over any [`TapeOps`], rewound to BOT as `open_read` does —
    /// how the tests put the real cursor code over the in-memory tape.
    #[cfg(test)]
    pub(crate) fn from_ops(dev: Box<dyn TapeOps>, usable_bytes: u64) -> Result<Self> {
        dev.rewind()?;
        Ok(Self::at_bot(dev, usable_bytes))
    }

    /// The st commands this store has issued since it opened (issue #416
    /// item 12).
    pub fn motions(&self) -> Motions {
        self.dev.counts.get()
    }

    /// The cursor, if st's own count agrees with it; otherwise
    /// [`FileCursor::Unknown`], so the read repositions from BOT.
    ///
    /// Why ask st at all, when tapectl is the only thing moving this tape
    /// (the st driver refuses a second open, and the SG commands tapectl
    /// issues — MAM, log pages, inquiry — never move it): because a cursor
    /// that is wrong by one reads file N+1 as file N, and in the chain walk
    /// that is a `ContentHashMismatch` or `NavigationDisagreement` — both
    /// `proves_medium_bad`, so a sound cartridge would be quarantined
    /// (ADR-0012's asymmetric cost). `MTIOCGET` moves no tape and costs
    /// microseconds; a disagreement can only cost a rewind, never a read of
    /// the wrong file.
    fn trusted_cursor(&self) -> FileCursor {
        if self.cursor == FileCursor::Unknown {
            return FileCursor::Unknown;
        }
        match self.dev.position() {
            Ok(st) if self.cursor.agrees_with(st) => self.cursor,
            Ok(st) => {
                tracing::warn!(
                    cursor = %self.cursor.describe(),
                    st_file = st.file_number,
                    st_block = st.block_number,
                    "tape position disagrees with the st driver's count; repositioning from BOT"
                );
                FileCursor::Unknown
            }
            Err(e) => {
                tracing::warn!(
                    cursor = %self.cursor.describe(),
                    err = %e,
                    "could not read the st driver's position; repositioning from BOT"
                );
                FileCursor::Unknown
            }
        }
    }

    /// Put the head at the start of tape file `target`, moving it as little
    /// as the cursor allows. The cursor is `Unknown` while the tape moves, so
    /// an error anywhere leaves it there and the next read rewinds.
    fn locate(&mut self, target: u32) -> Result<()> {
        let from = self.trusted_cursor();
        self.cursor = FileCursor::Unknown;
        match from.plan(target) {
            Move::Stay => {}
            Move::Forward(k) => self.dev.forward_space_file(k as i32)?,
            Move::FromBot(k) => {
                self.dev.rewind()?;
                if k > 0 {
                    self.dev.forward_space_file(k as i32)?;
                }
            }
        }
        self.cursor = FileCursor::AtStart(target);
        Ok(())
    }
}

impl Store for TapeStore {
    fn capacity(&mut self) -> Result<CapacityReport> {
        Ok(CapacityReport {
            usable_bytes: self.usable_bytes,
        })
    }

    /// The write path does not use the cursor: a write leaves it `Unknown`,
    /// so the first read after any write rewinds, exactly as before #389.
    fn execute(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64> {
        self.cursor = FileCursor::Unknown;
        self.dev.write_stream(src, len, sync)
    }

    /// The device's: its block writes retry st's refusals through
    /// `tape::ioctl::write_block_retrying`, and it keeps the warning for its
    /// life, which is this store's.
    fn early_warning(&self) -> Option<EarlyWarning> {
        self.dev.early_warning()
    }

    /// The device's: what its open decided (#388).
    fn protection(&self) -> Protection {
        self.dev.protection()
    }

    /// The drive's own: armed, READ POSITION's short form on its sg node
    /// (item 174); unarmed, st's `MTIOCPOS`. Moves no tape, so the cursor
    /// stands.
    fn logical_position(&mut self) -> Result<Option<u64>> {
        self.dev.logical_position()
    }

    /// The device's (item 175). Moves no tape.
    fn arm_read_check(&mut self) -> Result<bool> {
        self.dev.arm_read_check()
    }

    // confirm: default trait method (T6 finding #1) — identical to what this
    // impl used to define directly. Its chain walk reads in ascending
    // position order after the seal marker, which is what lets the cursor
    // below make it one forward pass (issue #389).

    /// The tape read runs on its own thread, ahead of `sink` by up to the
    /// pool's capacity (issue #390), so the drive keeps streaming while the
    /// sink hashes or writes to disk. The cursor follows how the TAPE read
    /// ended, whatever the sink did: a sink that fails stops the read at its
    /// next block (an error, so `Unknown`); one that fails after the read
    /// already crossed the filemark leaves the head, truthfully, at the
    /// next file.
    fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
        self.locate(position)?;
        let dev = &mut self.dev;
        let delivered =
            pipeline::read_through(&mut self.pool, |pipe| dev.read_file_streaming(pipe), sink);
        self.cursor = FileCursor::after_read(position, &delivered.produced);
        delivered
            .sink
            .map_err(|e| TapectlError::TapeIo(format!("sink write: {e}")))?;
        delivered.produced.map(|(n, _)| n)
    }

    /// Overrides the default so a tape stops after the first block(s)
    /// instead of streaming a whole slice to a sink that discards it. That
    /// usually leaves the head inside the file ([`FileCursor::Within`]).
    fn read_file_head(
        &mut self,
        position: u32,
        max_bytes: u64,
        sink: &mut dyn Write,
    ) -> Result<u64> {
        self.locate(position)?;
        let read = self.dev.read_file_head(max_bytes, sink);
        self.cursor = FileCursor::after_read(position, &read);
        read.map(|(n, _)| n)
    }

    /// Always rewind + space, whatever the cursor says: this positions the
    /// next WRITE, and is kept exactly as it was before #389.
    fn reposition_for_resume(&mut self, file_index: u32) -> Result<()> {
        self.cursor = FileCursor::Unknown;
        self.dev.rewind()?;
        if file_index > 0 {
            self.dev.forward_space_file(file_index as i32)?;
        }
        self.cursor = FileCursor::AtStart(file_index);
        Ok(())
    }

    /// Rewind and space `file_index` filemarks. When the space fails, st's
    /// own count says why: END OF DATA (`GMT_EOD`) at file `m` below
    /// `file_index` means the tape holds `m` whole files, and the head is
    /// re-placed at the START of file `m` (rewind, space `m`) — a power
    /// loss can leave part of a file after the last filemark, and writing
    /// at end of data would append to it. Any other failure, or a count st
    /// has lost (`-1`) or that does not fall short of `file_index`, is the
    /// original error: no guess about where to write.
    fn reposition_at_most(&mut self, file_index: u32) -> Result<u32> {
        let spaced = self.reposition_for_resume(file_index);
        let Err(original) = spaced else {
            return Ok(file_index);
        };
        self.cursor = FileCursor::Unknown;
        let st = self.dev.position()?;
        let held = match u32::try_from(st.file_number) {
            Ok(m) if st.at_eod && m < file_index => m,
            _ => return Err(original),
        };
        tracing::warn!(
            wanted = file_index,
            on_medium = held,
            "the medium ends before the resume cursor"
        );
        self.reposition_for_resume(held)?;
        Ok(held)
    }

    /// Rewind and space forward one filemark. A filemark found means
    /// something is recorded. A space that fails is blank only when st says
    /// it stopped at END OF DATA (`GMT_EOD`: the drive answered BLANK CHECK,
    /// `st.c` sets `eof = ST_EOD`) having spaced over nothing (`mt_fileno`
    /// 0, from the drive's residual). A medium error, a lost count (`-1`),
    /// or a count the residual did not bring back to 0 is no evidence.
    ///
    /// Blind spot, accepted: a tape whose only content is data with no
    /// filemark after it also spaces to EOD at file 0. That is never a
    /// sealed volume of tapectl's (a seal ends with a synchronous filemark), and
    /// st writes a filemark whenever a written file is closed.
    fn blank_at_bot(&mut self) -> Result<bool> {
        self.cursor = FileCursor::Unknown;
        self.dev.rewind()?;
        match self.dev.forward_space_file(1) {
            Ok(()) => Ok(false),
            Err(_) => {
                let st = self.dev.position()?;
                Ok(st.at_eod && st.file_number == 0)
            }
        }
    }

    /// st's own status after the failed read: `GMT_EOD` (the space or read
    /// ran into BLANK CHECK) with the head in a file numbered at or below
    /// `position`. A count st has lost (`-1`), a head past `position`, or a
    /// failure that was not END OF DATA (a medium error, a block-size
    /// mismatch, a transport error) is no evidence -- the same facts
    /// [`Self::reposition_at_most`] acts on. `file_number == position` is
    /// the read that met END OF DATA inside the file it was asked for: a
    /// file with no filemark after it is no complete file, and a write
    /// session that died inside its own seal leaves exactly that.
    fn eod_at_or_before(&mut self, position: u32) -> Result<bool> {
        let st = self.dev.position()?;
        Ok(st.at_eod && u32::try_from(st.file_number).is_ok_and(|m| m <= position))
    }

    /// st's own file number, when its status shows END OF DATA: the
    /// filemarks the space or read crossed from the beginning of the tape
    /// before it met end of data, so the whole files the medium holds — the
    /// count [`Self::reposition_at_most`] repositions to. A count st has
    /// lost (`-1`), or a status that is not END OF DATA, is no evidence.
    fn files_on_medium(&mut self) -> Result<Option<u32>> {
        let st = self.dev.position()?;
        Ok(st
            .at_eod
            .then(|| u32::try_from(st.file_number).ok())
            .flatten())
    }
    /// Short: the trait's filemark at BOT. Long: rewind, the st long erase,
    /// rewind. The cursor is `Unknown` after either, so the next read
    /// rewinds.
    fn erase(&mut self, mode: EraseMode) -> Result<()> {
        self.cursor = FileCursor::Unknown;
        match mode {
            EraseMode::Short => {
                self.reposition_for_resume(0)?;
                self.execute(&mut io::empty(), 0, true)?;
            }
            EraseMode::Long => {
                self.dev.rewind()?;
                self.dev.erase_long()?;
                self.dev.rewind()?;
            }
        }
        self.cursor = FileCursor::Unknown;
        Ok(())
    }
}

/// An in-memory store: proves the interface is medium-agnostic (the "second
/// store implementable without touching Layout code" acceptance) and lets
/// `confirm` and the write session be unit-tested without a tape. Stores
/// PADDED bytes (zero-filled to `block_size`, mirroring tape semantics) so
/// the truncate-then-hash logic in [`chain_walk`] is exercised identically
/// to `TapeStore`.
pub struct MemStore {
    /// Every file's on-tape (padded) bytes, in write order == position.
    pub files: Vec<Vec<u8>>,
    /// Whether each corresponding file used a synchronous filemark.
    pub syncs: Vec<bool>,
    block_size: usize,
    usable_bytes: u64,
    /// The hard end: a block that would take the cumulative padded bytes
    /// recorded past this is refused, every time. See
    /// [`Self::with_enospc_after`].
    enospc_after_bytes: Option<u64>,
    /// How the medium answers past its early warning, and the hazards a
    /// test can set (#420).
    end: MediumEnd,
    /// The bytes `execute` has accepted since the store was made, and the
    /// early warning once a block was refused (#420).
    warning: EarlyWarningState,
    /// What the store reports its open decided about LBP (#388).
    protection: Protection,
    /// The refusals a test set, each answered once ([`LbpRefusalAt`]).
    lbp_refusals: Vec<LbpRefusalAt>,
    /// `TAPECTL_TEST_LBP_CORRUPT_BLOCK`'s double ([`Self::with_lbp_corrupt_blocks`]).
    lbp_corrupt: crate::tape::lbp::CorruptBlocks,
    /// Where the last refusal left the drive, until the next reposition.
    refused_at: Option<u64>,
    /// [`Store::arm_read_check`] was asked (item 175).
    pub read_check_armed: bool,
}

/// A refusal under Logical Block Protection a test sets on a double (#388,
/// ADR-0012 item 174), as the drive gives one: the block it refused, the
/// tape file whose write the EIO comes back on (the same file, or a later
/// one — st and the drive write behind), and where the drive's position is
/// afterwards. When it comes, the files from the refused one onward are
/// gone from the medium (the drive discards what follows a refused block),
/// the write fails with [`TapectlError::LbpRefusal`], and
/// [`Store::logical_position`] answers the drive's position until the next
/// reposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LbpRefusalAt {
    /// The tape file holding the refused block.
    pub file: u32,
    /// The refused block within it, from 0.
    pub block: u64,
    /// The tape file whose write returns the EIO: `file` or later.
    pub surfaces_in: u32,
    /// mhvtl's way: the block was stored before it was refused, so the
    /// position is one past it. The HP's: at the refused block.
    pub stored_before_refusing: bool,
}

impl LbpRefusalAt {
    /// The HP's way: the EIO on file `surfaces_in`'s write, for block
    /// `block` of file `file`, the position at that block.
    pub fn deferred(file: u32, block: u64, surfaces_in: u32) -> Self {
        Self {
            file,
            block,
            surfaces_in,
            stored_before_refusing: false,
        }
    }

    /// The logical position after it, on a medium holding
    /// `objects_before` blocks and filemarks before `self.file`.
    pub(crate) fn position(&self, objects_before: u64) -> u64 {
        objects_before + self.block + u64::from(self.stored_before_refusing)
    }

    /// The error the write returns.
    pub(crate) fn error(&self) -> TapectlError {
        TapectlError::LbpRefusal(format!(
            "write: Input/output error (os error 5) — the drive refused block {} of tape file {} \
             (the test double's refusal, surfacing in the write of file {})",
            self.block, self.file, self.surfaces_in
        ))
    }
}

/// How a test double's medium answers block writes and filemarks at its end
/// (#420): st's behaviour past the early warning as measured on home2's HP
/// LTO-6 (`docs/runs/2026-10-20-lto6-profile-and-lbp.md`), shared by
/// [`MemStore`] and the in-memory `FakeTape` so both drive
/// [`write_block_retrying`] the way the drive does. Positions are stored
/// bytes from the beginning of the medium. `TapeDevice`'s test hook
/// (`TAPECTL_TEST_EARLY_WARNING_AT`, [`TapeStore::open`]) runs the same
/// model in front of a real drive, counting from the store's open.
///
/// - **The early warning** (`early_warning_at`): the block whose end reaches
///   it is accepted and arms a refusal. The next block write is refused at
///   once with ENOSPC and writes nothing; the one after is accepted and
///   arms again; and so on — `refusal_run` refusals after each accepted
///   block (st's usual is 1; runs of up to 3 were measured).
/// - **A filemark** is accepted at once and disarms: after the warning, the
///   immediate filemark, the seal block and the synchronous filemark were
///   each accepted on their first attempt.
/// - **The hard end** (the double's own capacity, passed in): a block that
///   would take the medium past it is refused, every time.
/// - **Hazards a test sets:** `refused_blocks_land` — a "refused" block was
///   in fact written, so the retry duplicates it (what the readback past the
///   warning must catch, ADR-0012 item 114); `filemarks_refused_from` — a
///   filemark is refused once the medium holds that many bytes (W3, W6).
/// - Any head motion ends the alternation, as st's own state ends on one.
#[derive(Debug, Clone, Default)]
pub(crate) struct MediumEnd {
    pub(crate) early_warning_at: Option<u64>,
    /// Refusals after each accepted block past the warning; 0 means 1.
    pub(crate) refusal_run: u32,
    pub(crate) refused_blocks_land: bool,
    pub(crate) filemarks_refused_from: Option<u64>,
    /// The refused filemark fails with EIO, st's errno for a WRITE FILEMARKS
    /// the drive refuses (review 16 WP-14), and not the ENOSPC only st's own
    /// flush of a held block gives.
    pub(crate) filemarks_refused_with_eio: bool,
    /// Refusals armed for the next block writes.
    armed: u32,
}

impl MediumEnd {
    /// st's answer to one block `write(2)` on a medium holding `stored`
    /// bytes, whose hard end is `hard_end`. `land` records bytes on the
    /// medium.
    pub(crate) fn write_block(
        &mut self,
        stored: u64,
        hard_end: Option<u64>,
        block: &[u8],
        land: &mut dyn FnMut(&[u8]),
    ) -> io::Result<usize> {
        let len = block.len() as u64;
        if hard_end.is_some_and(|end| stored + len > end) {
            return Err(io::Error::from_raw_os_error(nix::libc::ENOSPC));
        }
        if self.refuses_block() {
            if self.refused_blocks_land {
                land(block);
            }
            return Err(io::Error::from_raw_os_error(nix::libc::ENOSPC));
        }
        land(block);
        self.block_landed(stored, len);
        Ok(block.len())
    }

    /// The first half of [`Self::write_block`], for a medium whose bytes
    /// land somewhere this model does not hold (`TapeDevice`'s test hook,
    /// `TAPECTL_TEST_EARLY_WARNING_AT`): whether st refuses the next block
    /// write. A refusal is spent by asking.
    pub(crate) fn refuses_block(&mut self) -> bool {
        if self.armed == 0 {
            return false;
        }
        self.armed -= 1;
        true
    }

    /// The second half of [`Self::write_block`]: `len` bytes landed on a
    /// medium that held `stored`. The block whose end reaches the early
    /// warning, and every block after it, arms the next refusal.
    pub(crate) fn block_landed(&mut self, stored: u64, len: u64) {
        if self.early_warning_at.is_some_and(|at| stored + len >= at) {
            self.armed = self.refusal_run.max(1);
        }
    }

    /// st's answer to one filemark on a medium holding `stored` bytes. Never
    /// retried by the store (W3).
    pub(crate) fn write_filemark(&mut self, stored: u64) -> io::Result<()> {
        if self.filemarks_refused_from.is_some_and(|at| stored >= at) {
            return Err(io::Error::from_raw_os_error(
                if self.filemarks_refused_with_eio {
                    nix::libc::EIO
                } else {
                    nix::libc::ENOSPC
                },
            ));
        }
        self.filemark_landed();
        Ok(())
    }

    /// A filemark was written: it ends the alternation, as after the
    /// measured warning the filemark, the seal block and the synchronous
    /// filemark were each accepted at once.
    pub(crate) fn filemark_landed(&mut self) {
        self.armed = 0;
    }

    /// The model `TAPECTL_TEST_EARLY_WARNING_AT` runs on a real device: st's
    /// early warning after `at` bytes, one refusal after each block accepted
    /// past it, filemarks accepted, and no hard end and no hazard (the drive's
    /// own hard end stays the drive's).
    pub(crate) fn early_warning_only(at: u64) -> Self {
        Self {
            early_warning_at: Some(at),
            ..Self::default()
        }
    }

    /// The head moved: st's alternation starts again.
    pub(crate) fn moved(&mut self) {
        self.armed = 0;
    }
}

impl MemStore {
    /// A fresh store with the given block size and an effectively unlimited
    /// capacity; chain with [`Self::with_usable_bytes`] to exercise
    /// capacity-gated tests.
    pub fn new(block_size: usize) -> Self {
        Self {
            files: Vec::new(),
            syncs: Vec::new(),
            block_size,
            usable_bytes: u64::MAX,
            enospc_after_bytes: None,
            end: MediumEnd::default(),
            warning: EarlyWarningState::default(),
            protection: Protection::NotApplicable,
            lbp_refusals: Vec::new(),
            lbp_corrupt: crate::tape::lbp::CorruptBlocks::default(),
            refused_at: None,
            read_check_armed: false,
        }
    }

    /// Report `protection` as the store's open's decision (#388): what a
    /// write session records on the volume.
    pub fn with_protection(mut self, protection: Protection) -> Self {
        self.protection = protection;
        self
    }

    /// Refuse a write under LBP as `at` says (#388, item 174), once. Several
    /// can be set; each is answered by the write of its `surfaces_in` file.
    pub fn with_lbp_refusal(mut self, at: LbpRefusalAt) -> Self {
        self.lbp_refusals.push(at);
        self
    }

    /// `TAPECTL_TEST_LBP_CORRUPT_BLOCK=n1[,n2…]` as a drive answers it
    /// (#388, F5): the store counts its block writes from 1 as
    /// `TapeDevice` does, re-sent blocks too ([`crate::tape::lbp::CorruptBlocks`]),
    /// and refuses each listed one as mhvtl refuses a bad CRC — at once, in
    /// the write of its own file, the position at the refused block.
    pub fn with_lbp_corrupt_blocks(mut self, blocks: &[u64]) -> Self {
        self.lbp_corrupt = crate::tape::lbp::CorruptBlocks::new(blocks);
        self
    }

    /// Blocks and filemarks before tape file `file` on this medium.
    fn objects_before(&self, file: usize) -> u64 {
        let bs = self.block_size.max(1) as u64;
        self.files[..file.min(self.files.len())]
            .iter()
            .map(|f| f.len() as u64 / bs + 1)
            .sum()
    }

    /// The drive's early warning after `bytes` stored bytes on the medium
    /// (#420): from the block that reaches it, st's alternation
    /// ([`MediumEnd`]) — a block refused at once after each one accepted,
    /// which `execute` retries through the real
    /// `tape::ioctl::write_block_retrying`, so every entry still lands
    /// whole and [`Store::early_warning`] reports it. The hard end stays
    /// [`Self::with_enospc_after`].
    pub fn with_early_warning_after(mut self, bytes: u64) -> Self {
        self.end.early_warning_at = Some(bytes);
        self
    }

    /// Past the early warning, refuse `run` block writes after each one
    /// accepted, not one (#420: runs of up to 3 were measured). More than
    /// 16 is the hard end at the next block.
    pub fn with_refusal_run(mut self, run: u32) -> Self {
        self.end.refusal_run = run;
        self
    }

    /// The hazard the readback past the early warning exists for (#420,
    /// ADR-0012 item 114): a block st reported refused was in fact written,
    /// so the retry writes it twice and the entry holds one block too many.
    pub fn with_refused_blocks_written(mut self) -> Self {
        self.end.refused_blocks_land = true;
        self
    }

    /// Refuse every filemark once the medium holds `bytes` stored bytes
    /// (#420 W3): the store never retries one, so the entry fails as a full
    /// medium.
    pub fn with_filemarks_refused_from(mut self, bytes: u64) -> Self {
        self.end.filemarks_refused_from = Some(bytes);
        self
    }

    /// [`Self::with_filemarks_refused_from`], the refusal being EIO: what st
    /// returns for a WRITE FILEMARKS the drive refuses (review 16 WP-14).
    pub fn with_filemarks_refused_with_eio(mut self) -> Self {
        self.end.filemarks_refused_with_eio = true;
        self
    }

    /// Override the capacity `capacity()` reports.
    pub fn with_usable_bytes(mut self, usable_bytes: u64) -> Self {
        self.usable_bytes = usable_bytes;
        self
    }

    /// Simulate a medium that runs out of space after `budget` cumulative
    /// padded bytes have been written — the HARD END (#420): a block that
    /// would cross the budget is refused every time, so the `execute()` call
    /// whose write would cross it fails with ENOSPC as a full medium after
    /// [`crate::tape::ioctl::MAX_REFUSALS_IN_A_ROW`] retries, and records
    /// nothing of that entry, mirroring a real full medium
    /// (`docs/design/layout-session.md`: on the hard end, stop, leave the
    /// tape unsealed, mark the session aborted). Without this, `execute()`
    /// can only fail via a genuinely truncated source — this is what makes
    /// the session's ENOSPC clean-abort path unit-testable with no tape
    /// hardware (T6 behavior 3). Distinct from [`Self::with_usable_bytes`]:
    /// that changes what `capacity()` *reports* (the pre-flight validate-time
    /// oracle); this changes what `execute()` *does* mid-write (the rare-miss
    /// backstop past that pre-flight gate, ADR-0007). Distinct, too, from
    /// [`Self::with_early_warning_after`], whose refusals are retried.
    pub fn with_enospc_after(mut self, budget: u64) -> Self {
        self.enospc_after_bytes = Some(budget);
        self
    }
}

impl Store for MemStore {
    fn capacity(&mut self) -> Result<CapacityReport> {
        Ok(CapacityReport {
            usable_bytes: self.usable_bytes,
        })
    }

    /// Block by block, as a tape takes it: each zero-padded block through
    /// the real `write_block_retrying` against [`MediumEnd`], then the
    /// filemark, never retried. An entry that fails — the hard end, a refused
    /// filemark, a short source — records nothing: a MemStore file is a
    /// whole file.
    fn execute(&mut self, src: &mut dyn Read, len: u64, sync: bool) -> Result<u64> {
        // #388: a refusal set for this file's write. The drive discarded the
        // refused block and everything after it.
        let index = self.files.len() as u32;
        if let Some(k) = self
            .lbp_refusals
            .iter()
            .position(|r| r.surfaces_in == index)
        {
            let at = self.lbp_refusals.remove(k);
            let keep = (at.file as usize).min(self.files.len());
            self.files.truncate(keep);
            self.syncs.truncate(keep);
            self.refused_at = Some(at.position(self.objects_before(keep)));
            self.end.moved();
            return Err(at.error());
        }
        let bs = self.block_size.max(1);
        let padded_len = pad_to_blocks(len, bs as u64);
        let before: u64 = self.files.iter().map(|f| f.len() as u64).sum();
        let mut file = Vec::with_capacity(padded_len as usize);
        let mut block = vec![0u8; bs];
        let mut read = 0u64;
        while read < len {
            let want = (len - read).min(bs as u64) as usize;
            let mut got = 0;
            while got < want {
                let n = src
                    .read(&mut block[got..want])
                    .map_err(|e| TapectlError::SourceIo(format!("read source: {e}")))?;
                if n == 0 {
                    return Err(TapectlError::SourceIo(format!(
                        "source exhausted after {} of {len} declared bytes",
                        read + got as u64
                    )));
                }
                got += n;
            }
            block[want..].fill(0);
            read += want as u64;
            if self.lbp_corrupt.next_block() {
                // The hook's double: the drive refuses this block, and the
                // file never lands.
                let at = LbpRefusalAt::deferred(index, file.len() as u64 / bs as u64, index);
                self.refused_at = Some(at.position(self.objects_before(index as usize)));
                self.end.moved();
                return Err(at.error());
            }
            let (end, hard_end) = (&mut self.end, self.enospc_after_bytes);
            write_block_retrying(
                |b| {
                    let stored = before + file.len() as u64;
                    end.write_block(stored, hard_end, b, &mut |l| file.extend(l))
                },
                &block,
                &mut self.warning,
            )
            .map_err(|e| write_error("MemStore write", &e))?;
        }
        self.end
            .write_filemark(before + file.len() as u64)
            .map_err(|e| write_error("MemStore filemark", &e))?;
        let written = file.len() as u64;
        self.files.push(file);
        self.syncs.push(sync);
        Ok(written)
    }

    /// `execute` retries refused blocks through the real
    /// `write_block_retrying`, and keeps the warning for the store's life.
    fn early_warning(&self) -> Option<EarlyWarning> {
        self.warning.warning()
    }

    fn protection(&self) -> Protection {
        self.protection.clone()
    }

    /// Where a refusal left the drive, or the end of what is recorded.
    fn logical_position(&mut self) -> Result<Option<u64>> {
        Ok(Some(
            self.refused_at
                .unwrap_or_else(|| self.objects_before(self.files.len())),
        ))
    }

    /// Recorded, for item 175's tests; true when the store reports LBP.
    fn arm_read_check(&mut self) -> Result<bool> {
        self.read_check_armed = true;
        Ok(self.protection.writes_checked())
    }

    // confirm: default trait method (T6 finding #1) — identical to what this
    // impl used to define directly.

    fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
        let bytes = self.files.get(position as usize).ok_or_else(|| {
            TapectlError::Other(format!("no file recorded at position {position}"))
        })?;
        sink.write_all(bytes)
            .map_err(|e| TapectlError::Other(format!("sink write: {e}")))?;
        Ok(bytes.len() as u64)
    }

    fn reposition_for_resume(&mut self, file_index: u32) -> Result<()> {
        self.files.truncate(file_index as usize);
        self.syncs.truncate(file_index as usize);
        self.end.moved();
        self.refused_at = None;
        Ok(())
    }

    /// The files recorded, up to `file_index`.
    fn reposition_at_most(&mut self, file_index: u32) -> Result<u32> {
        let held = file_index.min(self.files.len() as u32);
        self.reposition_for_resume(held)?;
        Ok(held)
    }

    /// Nothing recorded at all.
    fn blank_at_bot(&mut self) -> Result<bool> {
        Ok(self.files.is_empty())
    }

    /// No file recorded at `position` (the only way `read_file` fails).
    fn eod_at_or_before(&mut self, position: u32) -> Result<bool> {
        Ok(position as usize >= self.files.len())
    }

    /// Every file recorded is a whole one.
    fn files_on_medium(&mut self) -> Result<Option<u32>> {
        Ok(Some(self.files.len() as u32))
    }

    /// Short: the trait's filemark at BOT (one empty file). Long: nothing
    /// recorded at all.
    fn erase(&mut self, mode: EraseMode) -> Result<()> {
        match mode {
            EraseMode::Short => {
                self.reposition_for_resume(0)?;
                self.execute(&mut io::empty(), 0, true)?;
            }
            EraseMode::Long => {
                self.files.clear();
                self.syncs.clear();
                self.end.moved();
            }
        }
        Ok(())
    }
}

/// Test-only: a [`FakeTape`](crate::tape::fake::FakeTape) standing in for the
/// drive, so a test can run a command's real `TapeStore::open` /
/// `open_read` and see HOW it opened the drive (issue #407) — and, for a
/// refusal that must come before any tape contact, that it never opened it
/// at all (issue #406).
#[cfg(test)]
pub(crate) mod injected {
    use std::cell::RefCell;

    use super::{OpenMode, TapeStore};
    use crate::error::Result;
    use crate::tape::fake::FakeTape;

    thread_local! {
        static DRIVE: RefCell<Option<FakeTape>> = const { RefCell::new(None) };
    }

    /// While this lives, every `TapeStore::open`/`open_read` on this test's
    /// thread opens the installed fake instead of a device.
    pub(crate) struct InjectedDrive;

    impl InjectedDrive {
        pub(crate) fn install(fake: &FakeTape) -> Self {
            DRIVE.with(|d| *d.borrow_mut() = Some(fake.clone()));
            Self
        }
    }

    impl Drop for InjectedDrive {
        fn drop(&mut self) {
            DRIVE.with(|d| *d.borrow_mut() = None);
        }
    }

    /// Whether a fake stands in for the drive on this test's thread. The
    /// device path such a test passes names no node, on purpose, and the
    /// fake is what answers there: `drive_identity::ensure_drive_answers`
    /// asks here before it looks for the node (review 17 U1).
    pub(crate) fn installed() -> bool {
        DRIVE.with(|d| d.borrow().is_some())
    }

    /// The store over the installed fake, opened `mode` — `None` when no
    /// fake is installed, and the caller opens its device as in production.
    pub(super) fn open(mode: OpenMode, usable_bytes: u64) -> Option<Result<TapeStore>> {
        let fake = DRIVE.with(|d| d.borrow().clone())?;
        Some(
            fake.open_as(mode)
                .and_then(|()| TapeStore::from_ops(fake.boxed(), usable_bytes)),
        )
    }
}

/// A test store that writes down, in order, every read and every question
/// about the medium a reader asks of the store it wraps (ADR-0012 item
/// 344): what a `FakeTape`'s op log does not see (`blank_at_bot`,
/// `eod_at_or_before`, `files_on_medium` move no tape), and which bounded
/// read (`read_file_head`) or whole read (`read_file`) was asked for. Every
/// method `TapeStore` overrides is delegated, so the store under the journal
/// behaves as it would alone; `confirm` and `confirm_with` are not, so their
/// trait defaults run over the journal and its reads are written down too,
/// as they run over `TapeStore`.
#[cfg(test)]
pub(crate) mod journal {
    use std::io::Write;

    use super::Store;
    use crate::error::Result;

    /// One call the journal saw, by the position it named.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Call {
        ReadFile(u32),
        ReadFileHead(u32),
        BlankAtBot,
        EodAtOrBefore(u32),
        FilesOnMedium,
    }

    pub(crate) struct StoreJournal<S> {
        pub inner: S,
        pub calls: Vec<Call>,
    }

    impl<S> StoreJournal<S> {
        pub(crate) fn new(inner: S) -> Self {
            Self {
                inner,
                calls: Vec::new(),
            }
        }
    }

    impl<S: Store> Store for StoreJournal<S> {
        crate::delegate_store!(
            inner: capacity,
            execute,
            early_warning,
            protection,
            logical_position,
            arm_read_check,
            reposition_for_resume,
            reposition_at_most,
            erase
        );

        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            self.calls.push(Call::ReadFile(position));
            self.inner.read_file(position, sink)
        }

        fn read_file_head(
            &mut self,
            position: u32,
            max_bytes: u64,
            sink: &mut dyn Write,
        ) -> Result<u64> {
            self.calls.push(Call::ReadFileHead(position));
            self.inner.read_file_head(position, max_bytes, sink)
        }

        fn blank_at_bot(&mut self) -> Result<bool> {
            self.calls.push(Call::BlankAtBot);
            self.inner.blank_at_bot()
        }

        fn eod_at_or_before(&mut self, position: u32) -> Result<bool> {
            self.calls.push(Call::EodAtOrBefore(position));
            self.inner.eod_at_or_before(position)
        }

        fn files_on_medium(&mut self) -> Result<Option<u32>> {
            self.calls.push(Call::FilesOnMedium);
            self.inner.files_on_medium()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume::layout::{generate_front_index, generate_seal_marker, FrontIndexFile};
    use crate::volume::layout_model::{CapacityBudget, ContentSource, Layout, LayoutEntry};
    use std::io::Cursor;
    use std::path::PathBuf;

    const BS: u64 = 512 * 1024;

    // --- the journal's pass-through (ADR-0012 item 344) ------------------

    /// The methods the `impl` block that `header` opens (its text up to and
    /// including the `{`, found once in `code`) defines, by name: each `fn
    /// NAME` at the block's top level, and each method a `delegate_store!`
    /// there forwards. Comments and literals are not read.
    fn methods_of_impl(code: &str, header: &str) -> Vec<String> {
        use crate::source_walk::{ident_at, is_ident, non_code_at, skip_ws};
        assert_eq!(code.matches(header).count(), 1, "`{header}` once");
        let s = code.as_bytes();
        let (mut i, mut depth) = (code.find(header).unwrap() + header.len(), 1);
        let mut names = Vec::new();
        while i < s.len() && depth > 0 {
            if let Some((end, _)) = non_code_at(s, i) {
                i = end;
                continue;
            }
            if (i == 0 || !is_ident(s[i - 1])) && is_ident(s[i]) {
                let (word, end) = ident_at(s, i).unwrap();
                i = end;
                if depth == 1 && word == "fn" {
                    if let Some((name, _)) = ident_at(s, skip_ws(s, end)) {
                        names.push(name.to_string());
                    }
                } else if depth == 1 && word == "delegate_store" {
                    let open = end + code[end..].find('(').unwrap();
                    let close = open + code[open..].find(')').unwrap();
                    let list = &code[open + 1..close];
                    let list = list.split_once(':').map_or(list, |(_, l)| l);
                    names.extend(
                        list.split(',')
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                            .map(str::to_string),
                    );
                    i = close + 1;
                }
                continue;
            }
            match s[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        names
    }

    /// `StoreJournal` (above) forwards every method `TapeStore` overrides
    /// but `confirm` and `confirm_with`, whose trait defaults then run over
    /// the journal: its record of a confirm's reads is what `TapeStore` does
    /// only while `TapeStore` takes those defaults too. This holds it: an
    /// override of either on `TapeStore`, written out or delegated, fails
    /// here (and the journal would have to forward it, recording nothing),
    /// as does a method `TapeStore` overrides that the journal does not
    /// forward.
    #[test]
    fn tape_store_takes_the_trait_confirm_so_the_journal_records_it() {
        let production = crate::source_walk::production_sources()
            .into_iter()
            .find(|(path, _)| path == "store.rs")
            .expect("store.rs walked")
            .1;
        let tape = methods_of_impl(&production, "impl Store for TapeStore {");
        for name in ["read_file", "read_file_head", "blank_at_bot", "erase"] {
            assert!(
                tape.iter().any(|m| m == name),
                "positive control: TapeStore's {name} is seen: {tape:?}"
            );
        }
        for name in ["confirm", "confirm_with"] {
            assert!(
                !tape.iter().any(|m| m == name),
                "TapeStore overrides {name}: StoreJournal's record of a confirm no longer \
                 shows what TapeStore does ({tape:?})"
            );
        }
        // The journal is test code: read from the whole file.
        let whole =
            std::fs::read_to_string(crate::source_walk::crate_root().join("src/store.rs")).unwrap();
        let journal = methods_of_impl(
            &whole,
            &format!("impl<S: Store> Store for {}<S> {{", "StoreJournal"),
        );
        let unforwarded: Vec<&String> = tape.iter().filter(|m| !journal.contains(m)).collect();
        assert!(
            unforwarded.is_empty(),
            "StoreJournal does not forward what TapeStore overrides: {unforwarded:?}"
        );

        // The negative control: an override written out, and one delegated,
        // are seen; a name in a comment or a string, and a nested `fn`, are
        // not.
        let planted = r#"
impl Store for Planted {
    // fn confirm(&mut self) in a comment
    fn read_file(&mut self) -> &'static str {
        fn nested() {}
        "fn confirm_with"
    }
    crate::delegate_store!(dev: capacity, confirm_with);
    fn confirm(&mut self) {}
}
"#;
        assert_eq!(
            methods_of_impl(planted, "impl Store for Planted {"),
            ["read_file", "capacity", "confirm_with", "confirm"]
        );
    }

    // --- erase (ADR-0012 2026-10-12, `cartridge erase`) ------------------

    /// The short erase is one synchronous filemark at BOT, on both stores:
    /// File 0 then reads EMPTY and nothing follows it; the long erase leaves
    /// nothing, and the medium proves itself blank.
    #[test]
    fn erase_short_leaves_an_empty_file_zero_and_long_leaves_a_blank_tape() {
        use crate::tape::fake::{FakeTape, Op};
        let recorded = || vec![vec![1u8; 4096], vec![2u8; 4096], vec![3u8; 4096]];

        let mut mem = MemStore::new(4096);
        for f in recorded() {
            mem.execute(&mut Cursor::new(f), 4096, false).unwrap();
        }
        mem.erase(EraseMode::Short).unwrap();
        assert_eq!(mem.files, vec![Vec::<u8>::new()]);
        assert_eq!(mem.syncs, vec![true], "the filemark is synchronous");
        assert!(!mem.blank_at_bot().unwrap());
        mem.erase(EraseMode::Long).unwrap();
        assert!(mem.files.is_empty() && mem.blank_at_bot().unwrap());

        let fake = FakeTape::with_files(recorded(), 4096);
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        store.read_file(2, &mut io::sink()).unwrap();
        store.erase(EraseMode::Short).unwrap();
        assert_eq!(fake.state().files, vec![Vec::<u8>::new()]);
        assert!(fake.ops().contains(&Op::Write(0)), "{:?}", fake.ops());
        let mut file0 = Vec::new();
        assert_eq!(store.read_file(0, &mut file0).unwrap(), 0, "File 0 EMPTY");

        let fake = FakeTape::with_files(recorded(), 4096);
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        store.erase(EraseMode::Long).unwrap();
        assert!(fake.state().files.is_empty());
        assert!(fake.ops().contains(&Op::Erase(0)), "erased from BOT");
        assert!(store.blank_at_bot().unwrap());
    }

    /// Issue #460: after a read failed, `eod_at_or_before` tells a file the
    /// tape does not have from one it has and could not read. MemStore: no
    /// file recorded is the only way a read fails. TapeStore: st's own
    /// END-OF-DATA status, at or before the file asked for.
    #[test]
    fn eod_at_or_before_tells_an_absent_file_from_an_unreadable_one() {
        use crate::tape::fake::FakeTape;
        let mut mem = MemStore::new(4096);
        for _ in 0..3 {
            mem.execute(&mut Cursor::new(vec![1u8; 4096]), 4096, false)
                .unwrap();
        }
        assert!(!mem.eod_at_or_before(2).unwrap(), "file 2 is recorded");
        assert!(mem.eod_at_or_before(3).unwrap(), "the tape ends at 3");
        assert!(mem.eod_at_or_before(9).unwrap());

        let tape = |files: usize| {
            FakeTape::with_files((0..files).map(|i| vec![i as u8 + 1; 4096]).collect(), 4096)
        };
        // Past the end: the space fails at END OF DATA, with fewer files
        // recorded than asked for.
        let fake = tape(3);
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert!(store.read_file_head(7, 1, &mut io::sink()).is_err());
        assert!(store.eod_at_or_before(7).unwrap());
        // Exactly at the end the read does not fail; but a read that met
        // END OF DATA inside the file asked for (head numbered at it) is
        // that file not being a complete one.
        assert!(store.eod_at_or_before(3).unwrap(), "head at file 3, EOD");
        assert!(
            !store.eod_at_or_before(2).unwrap(),
            "head already past file 2 at EOD says nothing about file 2"
        );

        // A file that is there and will not read: not END OF DATA.
        let fake = tape(8);
        fake.state().unreadable = vec![7];
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert!(store.read_file_head(7, 1, &mut io::sink()).is_err());
        assert!(!store.eod_at_or_before(7).unwrap());

        // ... or that fails part-way through.
        let fake = tape(8);
        fake.state().fail_reads_at = vec![7];
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        let _ = store.read_file(7, &mut io::sink());
        assert!(!store.eod_at_or_before(7).unwrap());

        // A drive that cannot report its position gives no answer at all,
        // which the caller reads as no evidence.
        let fake = tape(3);
        let mut store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert!(store.read_file_head(7, 1, &mut io::sink()).is_err());
        fake.state().position_fails = true;
        assert!(store.eod_at_or_before(7).is_err());

        // The default (a store that cannot tell) is "no evidence".
        struct Plain(MemStore);
        impl Store for Plain {
            crate::delegate_store!(0: capacity, execute, read_file, reposition_for_resume);
        }
        assert!(!Plain(MemStore::new(4096)).eod_at_or_before(5).unwrap());
    }

    /// A store that cannot long-erase says so rather than pretending.
    #[test]
    fn the_default_store_erase_refuses_a_long_erase() {
        struct Plain(MemStore);
        impl Store for Plain {
            crate::delegate_store!(0: capacity, execute, read_file, reposition_for_resume);
        }
        let mut plain = Plain(MemStore::new(4096));
        plain
            .execute(&mut Cursor::new(vec![9u8; 10]), 10, false)
            .unwrap();
        assert!(plain.erase(EraseMode::Long).is_err());
        plain.erase(EraseMode::Short).unwrap();
        assert_eq!(
            plain.0.files,
            vec![Vec::<u8>::new()],
            "short is the default's"
        );
    }

    // --- basic Store mechanics ------------------------------------------

    #[test]
    fn memstore_records_entries_in_order() {
        let mut s = MemStore::new(BS as usize);
        s.execute(&mut Cursor::new(b"id-thunk".to_vec()), 8, false)
            .unwrap();
        s.execute(&mut Cursor::new(b"slice".to_vec()), 5, false)
            .unwrap();
        s.execute(&mut Cursor::new(b"op-envelope".to_vec()), 11, true)
            .unwrap();
        assert_eq!(s.files.len(), 3);
        assert_eq!(&s.files[0][..8], b"id-thunk");
        assert_eq!(s.syncs, vec![false, false, true]);
    }

    #[test]
    fn memstore_execute_pads_to_block_boundary_and_reports_padded_length() {
        let bs = 4096u64;
        let mut store = MemStore::new(bs as usize);
        let data = vec![7u8; 5000]; // not a multiple of 4096
        let committed = store
            .execute(&mut Cursor::new(data.clone()), data.len() as u64, false)
            .unwrap();
        let expected_padded = pad_to_blocks(data.len() as u64, bs);
        assert_eq!(committed, expected_padded);
        assert_eq!(store.files[0].len(), expected_padded as usize);
        assert_eq!(&store.files[0][..data.len()], &data[..]);
        assert!(store.files[0][data.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn memstore_execute_errors_if_source_is_shorter_than_declared_len() {
        let mut store = MemStore::new(4096);
        let short = b"only four".to_vec();
        assert!(store.execute(&mut Cursor::new(short), 100, false).is_err());
    }

    #[test]
    fn memstore_capacity_reports_configured_usable_bytes() {
        let mut store = MemStore::new(4096).with_usable_bytes(123_456);
        assert_eq!(store.capacity().unwrap().usable_bytes, 123_456);
    }

    #[test]
    fn read_file_errors_on_unknown_position() {
        let mut store = MemStore::new(4096);
        let mut sink = Vec::new();
        assert!(store.read_file(0, &mut sink).is_err());
    }

    #[test]
    fn read_file_round_trips_padded_bytes() {
        let mut store = MemStore::new(4096);
        store
            .execute(&mut Cursor::new(b"hello".to_vec()), 5, false)
            .unwrap();
        let mut sink = Vec::new();
        let n = store.read_file(0, &mut sink).unwrap();
        assert_eq!(n, 4096);
        assert_eq!(sink.len(), 4096);
        assert_eq!(&sink[..5], b"hello");
    }

    /// The default `read_file_head`: exactly `max_bytes` of the padded file,
    /// and the whole file when it is shorter than asked.
    #[test]
    fn read_file_head_delivers_a_bounded_prefix() {
        let mut store = MemStore::new(16);
        let payload: Vec<u8> = (0u8..40).collect(); // pads to 48
        store
            .execute(&mut &payload[..], payload.len() as u64, true)
            .unwrap();

        let mut head = Vec::new();
        let n = store.read_file_head(0, 10, &mut head).unwrap();
        assert_eq!(n, 10);
        assert_eq!(head, (0u8..10).collect::<Vec<_>>());

        let mut all = Vec::new();
        let n = store.read_file_head(0, 1_000_000, &mut all).unwrap();
        assert_eq!(n, 48, "shorter than asked: the whole padded file");
        assert_eq!(&all[..40], &payload[..]);
    }

    // --- reposition_for_resume (T6) -------------------------------------

    #[test]
    fn reposition_for_resume_truncates_files_and_syncs_to_the_given_index() {
        let mut store = MemStore::new(4096);
        for b in [b'a', b'b', b'c', b'd'] {
            store.execute(&mut Cursor::new(vec![b]), 1, false).unwrap();
        }
        assert_eq!(store.files.len(), 4);

        store.reposition_for_resume(2).unwrap();
        assert_eq!(store.files.len(), 2, "files at/after index 2 discarded");
        assert_eq!(store.syncs.len(), 2, "syncs at/after index 2 discarded");
        assert_eq!(store.files[0][0], b'a');
        assert_eq!(store.files[1][0], b'b');

        // Writing after reposition continues from that index — the next
        // execute() becomes the new "file 2", exactly like a fresh session
        // starting there.
        store
            .execute(&mut Cursor::new(vec![b'X']), 1, false)
            .unwrap();
        assert_eq!(store.files.len(), 3);
        assert_eq!(store.files[2][0], b'X');
    }

    #[test]
    fn reposition_for_resume_to_zero_discards_everything_restart_from_bot() {
        // The "zero slices written" cursor-rule case: restart from BOT means
        // discarding anything the crashed attempt had written, even front-zone
        // metadata that happened to land before the crash.
        let mut store = MemStore::new(4096);
        store
            .execute(&mut Cursor::new(vec![1u8]), 1, false)
            .unwrap();
        store
            .execute(&mut Cursor::new(vec![2u8]), 1, false)
            .unwrap();
        store.reposition_for_resume(0).unwrap();
        assert!(store.files.is_empty());
        assert!(store.syncs.is_empty());
    }

    // --- ENOSPC injection (T6 behavior 3 support) ------------------------

    #[test]
    fn with_enospc_after_lets_writes_succeed_under_budget() {
        let mut store = MemStore::new(4096).with_enospc_after(4096 * 3);
        for _ in 0..3 {
            assert!(store.execute(&mut Cursor::new(vec![1u8]), 1, false).is_ok());
        }
    }

    #[test]
    fn with_enospc_after_fails_the_write_that_would_cross_the_budget() {
        let mut store = MemStore::new(4096).with_enospc_after(4096 * 2);
        // Each 1-byte write pads to a full 4096-byte block, so the third
        // call would push cumulative bytes to 3*4096 > the 2*4096 budget.
        assert!(store.execute(&mut Cursor::new(vec![1u8]), 1, false).is_ok());
        assert!(store.execute(&mut Cursor::new(vec![1u8]), 1, false).is_ok());
        let err = store.execute(&mut Cursor::new(vec![1u8]), 1, false);
        assert!(
            matches!(err, Err(TapectlError::MediumFull(ref m)) if m.contains("os error 28")),
            "third write must simulate ENOSPC: {err:?}"
        );
        // The failed call must not have recorded a partial/corrupt entry.
        assert_eq!(store.files.len(), 2);
    }

    // --- the early warning (#420, `volume-format-v3.md` §5.2) -----------

    /// `n` blocks of `byte`, for the 4096-byte-block stores below.
    fn blocks(byte: u8, n: usize) -> Vec<u8> {
        vec![byte; n * 4096]
    }

    fn put(store: &mut dyn Store, bytes: &[u8]) -> Result<u64> {
        store.execute(&mut Cursor::new(bytes.to_vec()), bytes.len() as u64, false)
    }

    /// MemStore past its early warning: st's alternation, retried by the
    /// real `write_block_retrying`, so every entry lands whole and once, and
    /// `early_warning()` reports it from the first refusal on — `None`
    /// before, and sticky after, a reposition included.
    #[test]
    fn memstore_with_early_warning_after_lands_whole_entries_and_reports_it() {
        let mut store = MemStore::new(4096).with_early_warning_after(3 * 4096);
        put(&mut store, &blocks(1, 2)).unwrap();
        assert_eq!(store.early_warning(), None);
        put(&mut store, &blocks(2, 3)).unwrap();
        assert_eq!(
            store.early_warning(),
            Some(EarlyWarning {
                bytes_at: 3 * 4096,
                refusals: 2
            })
        );
        put(&mut store, &blocks(3, 1)).unwrap();
        assert_eq!(store.files, vec![blocks(1, 2), blocks(2, 3), blocks(3, 1)]);
        store.reposition_for_resume(3).unwrap();
        assert_eq!(store.early_warning().unwrap().refusals, 2, "sticky");
    }

    /// The hard end past the warning: the entry fails as a full medium and,
    /// a MemStore file being a whole file, records nothing of it. The
    /// warning came first and stays.
    #[test]
    fn memstore_hard_end_past_the_warning_records_nothing_of_the_entry() {
        let mut store = MemStore::new(4096)
            .with_early_warning_after(4096)
            .with_enospc_after(3 * 4096);
        // The block that reaches the warning arms a refusal; the filemark
        // after it disarms, as on the drive.
        put(&mut store, &blocks(1, 1)).unwrap();
        assert_eq!(store.early_warning(), None);
        let err = put(&mut store, &blocks(2, 4)).unwrap_err();
        assert!(matches!(err, TapectlError::MediumFull(_)), "{err:?}");
        assert_eq!(store.files, vec![blocks(1, 1)]);
        assert_eq!(
            store.early_warning(),
            Some(EarlyWarning {
                bytes_at: 2 * 4096,
                refusals: 1 + 16
            }),
            "one refusal retried at the warning, sixteen at the hard end"
        );
    }

    /// MemStore's hazards, the same model as the FakeTape's: a refused block
    /// that was written doubles under the retry; a refused filemark fails
    /// the entry at once, unretried, with no refusal counted.
    #[test]
    fn memstore_hazards_double_a_refused_block_and_refuse_a_filemark() {
        let mut store = MemStore::new(4096)
            .with_early_warning_after(4096)
            .with_refused_blocks_written();
        put(&mut store, &[blocks(1, 1), blocks(2, 1)].concat()).unwrap();
        assert_eq!(store.files, vec![[blocks(1, 1), blocks(2, 2)].concat()]);

        let mut store = MemStore::new(4096).with_filemarks_refused_from(2 * 4096);
        put(&mut store, &blocks(1, 1)).unwrap();
        let err = put(&mut store, &blocks(2, 1)).unwrap_err();
        assert!(matches!(err, TapectlError::MediumFull(_)), "{err:?}");
        assert_eq!((store.files.len(), store.early_warning()), (1, None));
    }

    /// The same medium behind `TapeStore` (its device the FakeTape) and
    /// behind MemStore: the same files, and the same warning reported
    /// through `Store::early_warning` — the session's one question.
    #[test]
    fn tape_and_memory_stores_report_the_same_warning() {
        use crate::tape::fake::FakeTape;
        let fake = FakeTape::with_files(Vec::new(), 4096);
        fake.early_warning_at(5 * 4096);
        fake.state().end.refusal_run = 2;
        let mut tape = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        let mut mem = MemStore::new(4096)
            .with_early_warning_after(5 * 4096)
            .with_refusal_run(2);
        for store in [&mut tape as &mut dyn Store, &mut mem] {
            put(store, &blocks(1, 4)).unwrap();
            assert_eq!(store.early_warning(), None);
            put(store, &blocks(2, 3)).unwrap();
            put(store, &blocks(3, 2)).unwrap();
        }
        assert_eq!(fake.state().files, mem.files);
        assert_eq!(tape.early_warning(), mem.early_warning());
        assert_eq!(
            tape.early_warning(),
            Some(EarlyWarning {
                bytes_at: 5 * 4096,
                refusals: 2 * 2 + 2
            })
        );
        // A store over a new open of the same medium starts afresh.
        let reopened = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        assert_eq!(reopened.early_warning(), None);
    }

    /// `TAPECTL_TEST_EARLY_WARNING_AT` (#420) is read in one place, so no
    /// test sets it; if one did, every write store in this binary would act
    /// past an early warning.
    #[test]
    fn the_early_warning_test_hook_is_absent_by_default() {
        assert!(
            test_early_warning_at_from_env().is_none(),
            "{TEST_EARLY_WARNING_AT} must not be set in the test environment; if this fails, \
             something is exporting it and every write store refuses blocks"
        );
    }

    /// The hook takes a plain decimal byte count and nothing else: a
    /// mistyped value fails the open rather than writing as if unset.
    #[test]
    fn the_early_warning_test_hook_takes_a_plain_byte_count() {
        assert_eq!(parse_test_early_warning_at("123456"), Ok(123_456));
        assert_eq!(parse_test_early_warning_at(" 7 "), Ok(7));
        for bad in [
            "",
            "  ",
            "1G",
            "-5",
            "1e6",
            "0x10",
            "99999999999999999999999",
        ] {
            let err = parse_test_early_warning_at(bad).unwrap_err();
            assert!(err.contains(TEST_EARLY_WARNING_AT), "{bad:?}: {err}");
        }
        let said = test_early_warning_announcement("/dev/nstX", 42).join("\n");
        for want in [
            "TAPECTL_TEST_EARLY_WARNING_AT=42 is set",
            "/dev/nstX",
            "TEST hook",
            "Never set it for a real write",
        ] {
            assert!(said.contains(want), "{want:?} not in {said}");
        }
    }

    /// `TAPECTL_TEST_LBP_CORRUPT_BLOCK` (#388, F5) is read in one place and
    /// is not set here; if it were, every write store would refuse unless
    /// armed.
    #[test]
    fn the_lbp_corrupt_block_hook_is_absent_by_default() {
        assert!(
            test_lbp_corrupt_block_from_env().is_none(),
            "{TEST_LBP_CORRUPT_BLOCK} must not be set in the test environment"
        );
        let src = include_str!("store.rs");
        let body = crate::source_walk::production_text(src);
        assert_eq!(
            body.matches("test_hook::read(TEST_LBP_CORRUPT_BLOCK)")
                .count(),
            1,
            "read in one place, through the one test-hook reader (A13)"
        );
        assert_eq!(
            body.matches("test_lbp_corrupt_block_from_env().as_deref()")
                .count(),
            1,
            "and asked in one: the write store's open"
        );
        // #388: the open announces it once on stderr and once in the
        // session log (`progress::say`, counted in progress.rs), never also
        // through a tracing event, which main printed and teed a second time.
        let start = body
            .find("if let Some((blocks, lines)) = corrupt {")
            .expect("the open's announcement");
        let end = start
            + body[start..]
                .find("dev.fake_lbp_corrupt_blocks(&blocks);")
                .unwrap();
        let announce = &body[start..end];
        assert!(
            announce.contains("crate::progress::say(&line);"),
            "{announce}"
        );
        assert!(!announce.contains("tracing::"), "{announce}");
        assert!(!announce.contains("stderr_println"), "{announce}");
    }

    /// F5: the hook takes a block number from 1 and nothing else, applies
    /// only to an open that armed LBP for writes, and refuses — loudly,
    /// naming why — an open that did not, so a test cannot pass vacuously.
    #[test]
    fn the_lbp_corrupt_block_hook_refuses_an_open_that_is_not_armed() {
        let armed = Protection::Lbp { reads: true };
        assert_eq!(lbp_corrupt_hook(None, &armed, "/dev/nstX"), Ok(None));
        let (n, lines) = lbp_corrupt_hook(Some(" 3 "), &armed, "/dev/nstX")
            .unwrap()
            .unwrap();
        assert_eq!(n, vec![3u64]);
        let said = lines.join("\n");
        for want in [
            "TAPECTL_TEST_LBP_CORRUPT_BLOCK=3 is set",
            "/dev/nstX",
            "TEST hook",
            "Never set it for a real write",
        ] {
            assert!(said.contains(want), "{want:?} not in {said}");
        }
        for bad in ["", "0", "-1", "2k", "0x10", "99999999999999999999999"] {
            let err = lbp_corrupt_hook(Some(bad), &armed, "/dev/nstX").unwrap_err();
            assert!(err.contains(TEST_LBP_CORRUPT_BLOCK), "{bad:?}: {err}");
        }
        // The coordinator's 388b addition 2: a list, announced whole.
        let (n, lines) = lbp_corrupt_hook(Some("3, 7"), &armed, "/dev/nstX")
            .unwrap()
            .unwrap();
        assert_eq!(n, vec![3u64, 7]);
        let said = lines.join("\n");
        assert!(
            said.contains("TAPECTL_TEST_LBP_CORRUPT_BLOCK=3,7 is set"),
            "{said}"
        );
        assert!(said.contains("re-sent ones too"), "{said}");
        for bad in ["3,", ",3", "3,,7", "3,0", "3;7", "3 7"] {
            let err = lbp_corrupt_hook(Some(bad), &armed, "/dev/nstX").unwrap_err();
            assert!(
                err.contains("not a list of block numbers"),
                "{bad:?}: {err}"
            );
        }
        assert!(lbp_corrupt_hook(Some("3,7"), &Protection::NotApplicable, "/dev/nstX").is_err());
        let err = lbp_corrupt_hook(
            Some("3"),
            &Protection::Unavailable("st cannot carry it".into()),
            "/dev/nstX",
        )
        .unwrap_err();
        assert!(
            err.contains("not armed on /dev/nstX (st cannot carry it)") && err.contains("Refusing"),
            "{err}"
        );
        assert!(lbp_corrupt_hook(Some("3"), &Protection::NotApplicable, "/dev/nstX").is_err());
    }

    /// A store with no early warning answers `None` (the trait's default).
    #[test]
    fn the_default_store_has_no_early_warning_and_cannot_count_its_files() {
        struct Plain(MemStore);
        impl Store for Plain {
            crate::delegate_store!(0: capacity, execute, read_file, reposition_for_resume);
        }
        let mut plain = Plain(MemStore::new(4096).with_early_warning_after(0));
        put(&mut plain, &blocks(1, 2)).unwrap();
        assert!(plain.0.early_warning().is_some(), "positive control");
        assert_eq!(plain.early_warning(), None);
        assert_eq!(plain.files_on_medium().unwrap(), None);
    }

    // --- locate_seal (#420, `volume-format-v3.md` §1.2 rule 6) ------------

    /// File `i` of the fixtures below: one 4096-byte block of `i + 1`.
    fn nth_file(i: usize) -> Vec<u8> {
        vec![i as u8 + 1; 4096]
    }

    fn mem_holding(files: usize) -> MemStore {
        let mut mem = MemStore::new(4096);
        mem.files = (0..files).map(nth_file).collect();
        mem.syncs = vec![false; files];
        mem
    }

    fn tape_holding(files: usize) -> (TapeStore, crate::tape::fake::FakeTape) {
        let fake =
            crate::tape::fake::FakeTape::with_files((0..files).map(nth_file).collect(), 4096);
        (TapeStore::from_ops(fake.boxed(), 0).unwrap(), fake)
    }

    /// Only rewinds, forward spaces and reads: never READ POSITION or LOCATE.
    fn spaces_only(fake: &crate::tape::fake::FakeTape) {
        use crate::tape::fake::Op;
        let ops = fake.ops();
        assert!(
            ops.iter()
                .all(|op| matches!(op, Op::Rewind | Op::Space(_) | Op::ReadHead(_))),
            "{ops:?}"
        );
    }

    /// The tape holds a file at the planned position: that file, read
    /// there, whatever it holds.
    #[test]
    fn locate_seal_reads_the_planned_position() {
        let mut mem = mem_holding(6);
        assert_eq!(
            locate_seal(&mut mem, 5),
            SealLocation::File {
                position: 5,
                bytes: nth_file(5)
            }
        );
        assert_eq!(
            locate_seal(&mut mem, 2),
            SealLocation::File {
                position: 2,
                bytes: nth_file(2)
            },
            "a file that is not the last is still the one at the position"
        );
        let (mut tape, fake) = tape_holding(6);
        assert_eq!(locate_seal(&mut tape, 5), locate_seal(&mut mem, 5));
        spaces_only(&fake);
    }

    /// The medium ends before the planned position: the seal is the last
    /// file on it, numbered from the store's count — whether the space to
    /// the position fails at end of data or lands exactly on it (st reads 0
    /// bytes there, as from a filemark-only file).
    #[test]
    fn locate_seal_reads_the_last_file_when_the_medium_ends_before_the_plan() {
        let last = SealLocation::File {
            position: 3,
            bytes: nth_file(3),
        };
        let mut mem = mem_holding(4);
        assert_eq!(locate_seal(&mut mem, 9), last);
        assert_eq!(locate_seal(&mut mem, 4), last);
        for planned in [9, 4] {
            let (mut tape, fake) = tape_holding(4);
            assert_eq!(locate_seal(&mut tape, planned), last, "planned {planned}");
            spaces_only(&fake);
        }

        // A filemark-only last file is still the last file.
        let mut mem = mem_holding(2);
        mem.files[1].clear();
        assert_eq!(
            locate_seal(&mut mem, 6),
            SealLocation::File {
                position: 1,
                bytes: Vec::new()
            }
        );
    }

    /// A filemark-only file AT the planned position, on a medium that goes
    /// on past it, is that file: not the end of the medium.
    #[test]
    fn locate_seal_tells_an_empty_file_from_the_end_of_data() {
        let mut files: Vec<Vec<u8>> = (0..5).map(nth_file).collect();
        files[3].clear();
        let fake = crate::tape::fake::FakeTape::with_files(files, 4096);
        let mut tape = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert_eq!(
            locate_seal(&mut tape, 3),
            SealLocation::File {
                position: 3,
                bytes: Vec::new()
            }
        );
    }

    /// T9 (review round 1, ADR-0012 item 347 Q14): an empty read at the
    /// planned position whose END OF DATA probe then fails is unreadable, as
    /// a failed read with the same failed probe is (#460) — never the
    /// definite "a filemark-only file" an `unwrap_or(false)` made of it.
    /// Positive control: the same tape with a probe that answers is that
    /// filemark-only file.
    #[test]
    fn t9_locate_seal_reads_a_failed_probe_after_an_empty_read_as_unreadable() {
        let mut files: Vec<Vec<u8>> = (0..5).map(nth_file).collect();
        files[3].clear();
        let fake = crate::tape::fake::FakeTape::with_files(files.clone(), 4096);
        fake.state().position_fails = true;
        let mut tape = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        let got = locate_seal(&mut tape, 3);
        assert!(
            matches!(got, SealLocation::Unreadable { position: 3, .. }),
            "{got:?}"
        );

        let fake = crate::tape::fake::FakeTape::with_files(files, 4096);
        let mut tape = TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert_eq!(
            locate_seal(&mut tape, 3),
            SealLocation::File {
                position: 3,
                bytes: Vec::new()
            }
        );
    }

    /// A read that fails without END OF DATA shown at or before it is
    /// unreadable, never absent (#460): at the planned position, and at the
    /// last file of a medium that ends before it.
    #[test]
    fn locate_seal_never_reads_a_failed_read_as_absent() {
        let (mut tape, fake) = tape_holding(8);
        fake.state().unreadable = vec![7];
        assert!(matches!(
            locate_seal(&mut tape, 7),
            SealLocation::Unreadable { position: 7, .. }
        ));

        let (mut tape, fake) = tape_holding(4);
        fake.state().unreadable = vec![3];
        assert!(matches!(
            locate_seal(&mut tape, 9),
            SealLocation::Unreadable { position: 3, .. }
        ));
        spaces_only(&fake);

        // A drive that cannot report its status proves nothing.
        let (mut tape, fake) = tape_holding(4);
        fake.state().position_fails = true;
        assert!(matches!(
            locate_seal(&mut tape, 9),
            SealLocation::Unreadable { position: 9, .. }
        ));
    }

    /// END OF DATA proven, but a store that cannot count the files on its
    /// medium cannot say which is last: unreadable at the planned position,
    /// never absent.
    #[test]
    fn locate_seal_without_a_count_is_unreadable() {
        struct NoCount(MemStore);
        impl Store for NoCount {
            crate::delegate_store!(0: capacity, execute, read_file, reposition_for_resume, eod_at_or_before);
        }
        let got = locate_seal(&mut NoCount(mem_holding(4)), 9);
        assert!(
            matches!(&got, SealLocation::Unreadable { position: 9, error }
                if error.contains("cannot count")),
            "{got:?}"
        );
    }

    /// A medium with no file on it has no seal anywhere: absent, the one
    /// answer that needs END OF DATA at the beginning of the tape.
    #[test]
    fn locate_seal_on_an_empty_medium_is_absent() {
        assert_eq!(locate_seal(&mut mem_holding(0), 5), SealLocation::Absent);
        let (mut tape, fake) = tape_holding(0);
        assert_eq!(locate_seal(&mut tape, 5), SealLocation::Absent);
        spaces_only(&fake);
    }

    /// A file larger than any seal at the planned position is no seal, and
    /// is read no further than the cap; the medium is not searched past it.
    #[test]
    fn locate_seal_reports_an_oversized_file_and_reads_no_further() {
        let mut mem = mem_holding(3);
        mem.files[2] = vec![9; SMALL_FILE_CAP as usize + 4096];
        assert_eq!(
            locate_seal(&mut mem, 2),
            SealLocation::Oversized { position: 2 }
        );
        assert_eq!(locate_seal(&mut mem, 2).position(), Some(2));
        assert_eq!(SealLocation::Absent.position(), None);
    }

    // --- the write confirm's tier (issue #387) ---------------------------

    #[test]
    fn a_write_confirms_quick_unless_full_confirm_is_asked_for() {
        assert_eq!(Tier::write_confirm(false), Tier::Navigable);
        assert_eq!(Tier::write_confirm(true), Tier::Integrity);
        assert_eq!(Tier::Navigable.verify_type(), "quick");
        assert_eq!(Tier::Integrity.verify_type(), "full");
    }

    // --- confirm / chain_walk, via MemStore -----------------------------

    /// Build a small, self-consistent 6-file fixture (id_thunk, guide,
    /// restore_sh, front_index, one data slice, seal_marker) written into a
    /// `MemStore` by hand — no write session exists yet (T6). Returns the
    /// Layout `confirm` checks against and the store holding the matching
    /// bytes. `seal_hash_override` lets a test bind the seal marker to a
    /// deliberately wrong front-index hash.
    fn build_confirm_fixture(seal_hash_override: Option<&str>) -> (Layout, MemStore) {
        build_confirm_fixture_with(seal_hash_override, 1)
    }

    /// [`build_confirm_fixture`] with `n_slices` data slices at positions
    /// 4.., each a different byte pattern, and the seal marker after them.
    fn build_confirm_fixture_with(
        seal_hash_override: Option<&str>,
        n_slices: usize,
    ) -> (Layout, MemStore) {
        let id_thunk = b"ID THUNK CONTENT".to_vec();
        let guide = b"SYSTEM GUIDE CONTENT".to_vec();
        let restore_sh = b"#!/bin/sh\n# RESTORE.sh CONTENT\n".to_vec();
        // Deliberately not block-aligned.
        let slices: Vec<Vec<u8>> = (0..n_slices)
            .map(|i| vec![0xABu8.wrapping_add(i as u8); 300_000])
            .collect();
        let seal_pos = 4 + n_slices as u32;
        let total_files = seal_pos + 1;

        let id_hash = sha256_hex(&id_thunk);
        let guide_hash = sha256_hex(&guide);
        let restore_hash = sha256_hex(&restore_sh);
        let slice_hashes: Vec<String> = slices.iter().map(|s| sha256_hex(s)).collect();

        // File 3's own content: the front-index and seal-marker entries
        // stay size/hash-less (self-reference / not-yet-written); every
        // other entry carries its real size + on-tape hash.
        let mut fi_files = vec![
            FrontIndexFile {
                position: 0,
                type_label: "id_thunk",
                size_bytes: Some(id_thunk.len() as u64),
                sha256_encrypted: Some(id_hash.clone()),
            },
            FrontIndexFile {
                position: 1,
                type_label: "system_guide",
                size_bytes: Some(guide.len() as u64),
                sha256_encrypted: Some(guide_hash.clone()),
            },
            FrontIndexFile {
                position: 2,
                type_label: "restore_sh",
                size_bytes: Some(restore_sh.len() as u64),
                sha256_encrypted: Some(restore_hash.clone()),
            },
            FrontIndexFile {
                position: 3,
                type_label: "front_index",
                size_bytes: None,
                sha256_encrypted: None,
            },
        ];
        for (i, slice) in slices.iter().enumerate() {
            fi_files.push(FrontIndexFile {
                position: 4 + i as i32,
                type_label: "data_slice",
                size_bytes: Some(slice.len() as u64),
                sha256_encrypted: Some(slice_hashes[i].clone()),
            });
        }
        fi_files.push(FrontIndexFile {
            position: seal_pos as i32,
            type_label: "seal_marker",
            size_bytes: None,
            sha256_encrypted: None,
        });

        let fi_bytes = generate_front_index("FIXT01", &fi_files).into_bytes();
        let fi_hash = sha256_hex(&fi_bytes);
        let bound_hash = seal_hash_override.unwrap_or(&fi_hash);

        // The seal marker's embedded copy is MORE complete: fill in File 3's
        // own size + hash (known now, at seal time) before embedding.
        let mut seal_files = fi_files.clone();
        if let Some(e) = seal_files.iter_mut().find(|f| f.position == 3) {
            e.size_bytes = Some(fi_bytes.len() as u64);
            e.sha256_encrypted = Some(fi_hash.clone());
        }
        let seal_bytes =
            generate_seal_marker("FIXT01", total_files as i32, bound_hash, &seal_files)
                .into_bytes();

        let mut store = MemStore::new(BS as usize);
        store
            .execute(
                &mut Cursor::new(id_thunk.clone()),
                id_thunk.len() as u64,
                false,
            )
            .unwrap();
        store
            .execute(&mut Cursor::new(guide.clone()), guide.len() as u64, false)
            .unwrap();
        store
            .execute(
                &mut Cursor::new(restore_sh.clone()),
                restore_sh.len() as u64,
                false,
            )
            .unwrap();
        store
            .execute(
                &mut Cursor::new(fi_bytes.clone()),
                fi_bytes.len() as u64,
                false,
            )
            .unwrap();
        for slice in &slices {
            store
                .execute(&mut Cursor::new(slice.clone()), slice.len() as u64, false)
                .unwrap();
        }
        store
            .execute(
                &mut Cursor::new(seal_bytes.clone()),
                seal_bytes.len() as u64,
                true,
            )
            .unwrap();

        let mut entries = vec![
            LayoutEntry {
                position: 0,
                kind: ZoneKind::IdThunk,
                size_bytes: Some(id_thunk.len() as u64),
                sha256: Some(id_hash),
                source: ContentSource::Generated,
            },
            LayoutEntry {
                position: 1,
                kind: ZoneKind::SystemGuide,
                size_bytes: Some(guide.len() as u64),
                sha256: Some(guide_hash),
                source: ContentSource::Generated,
            },
            LayoutEntry {
                position: 2,
                kind: ZoneKind::RestoreSh,
                size_bytes: Some(restore_sh.len() as u64),
                sha256: Some(restore_hash),
                source: ContentSource::Generated,
            },
            LayoutEntry {
                position: 3,
                kind: ZoneKind::FrontIndex,
                size_bytes: Some(fi_bytes.len() as u64),
                sha256: Some(fi_hash),
                source: ContentSource::Generated,
            },
        ];
        for (i, slice) in slices.iter().enumerate() {
            entries.push(LayoutEntry {
                position: 4 + i as i32,
                kind: ZoneKind::Slice {
                    stage_slice_id: 1 + i as i64,
                },
                size_bytes: Some(slice.len() as u64),
                sha256: Some(slice_hashes[i].clone()),
                source: ContentSource::Staged(PathBuf::from(format!("/fixture/slice{i}.age"))),
            });
        }
        entries.push(LayoutEntry {
            position: seal_pos as i32,
            kind: ZoneKind::SealMarker,
            size_bytes: Some(seal_bytes.len() as u64),
            sha256: None,
            source: ContentSource::Generated,
        });

        let layout = Layout {
            label: "FIXT01".into(),
            volume_uuid: "uuid-fixt".into(),
            media_type: "LTO-6".into(),
            block_size: BS,
            budget: CapacityBudget {
                available_bytes: 1000 * BS,
                reserve_bytes: BS,
                plan_bound_bytes: None,
                span_tail_from: None,
            },
            entries,
        };

        (layout, store)
    }

    /// A `Store` whose `read_file` streams a file in small fixed-size
    /// chunks — via several separate `sink.write_all()` calls — rather than
    /// `MemStore::read_file`'s single whole-buffer `write_all`. Proves
    /// `chain_walk`'s content-file hashing sink correctly accumulates hash
    /// state and respects the true/padding truncation boundary across many
    /// pushes, the way a real tape read (`TapeDevice::read_file_streaming`,
    /// block-sized pushes) actually arrives — `MemStore`'s one-shot
    /// `write_all` cannot exercise this (issue #86). Only `read_file` is
    /// exercised by these tests (via `confirm`'s default trait method); the
    /// other three `Store` methods are unused here.
    struct ChunkedStore {
        files: Vec<Vec<u8>>,
        chunk_size: usize,
    }

    impl Store for ChunkedStore {
        fn capacity(&mut self) -> Result<CapacityReport> {
            unimplemented!("ChunkedStore only exercises read_file via confirm")
        }

        fn execute(&mut self, _src: &mut dyn Read, _len: u64, _sync: bool) -> Result<u64> {
            unimplemented!("ChunkedStore only exercises read_file via confirm")
        }

        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            let bytes = self.files.get(position as usize).ok_or_else(|| {
                TapectlError::Other(format!("no file recorded at position {position}"))
            })?;
            let mut total = 0u64;
            for chunk in bytes.chunks(self.chunk_size.max(1)) {
                sink.write_all(chunk)
                    .map_err(|e| TapectlError::Other(format!("sink write: {e}")))?;
                total += chunk.len() as u64;
            }
            Ok(total)
        }

        fn reposition_for_resume(&mut self, _file_index: u32) -> Result<()> {
            unimplemented!("ChunkedStore only exercises read_file via confirm")
        }
    }

    #[test]
    fn confirm_hashes_a_multi_chunk_content_file_correctly_via_genuine_streaming() {
        // Reuses build_confirm_fixture's well-formed 6-file layout and
        // on-tape bytes (already proven correct via the MemStore-backed
        // tests below), but re-hosts them in ChunkedStore, whose read_file
        // streams every file in small fixed chunks via several separate
        // write() calls — unlike MemStore's single write_all. This is the
        // genuine proof that chain_walk's content-file hashing sink
        // correctly accumulates state across many pushes and still trims
        // the true/padding boundary correctly when that boundary does NOT
        // land on a push boundary (300_000 is not a multiple of 4096) —
        // MemStore's one-shot write cannot exercise either property.
        let (layout, mem_store) = build_confirm_fixture(None);
        let mut store = ChunkedStore {
            files: mem_store.files,
            chunk_size: 4096, // several times smaller than the 300_000-byte slice
        };

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(
            evidence.mismatches,
            Vec::new(),
            "genuine multi-push content hashing must still pass: {:?}",
            evidence.mismatches
        );
        assert_eq!(evidence.files_checked, 6);
    }

    #[test]
    fn confirm_detects_corruption_in_a_multi_chunk_content_file_via_genuine_streaming() {
        // Same fixture/store as above, but corrupts the same byte
        // `confirm_detects_content_hash_mismatch_only_at_integrity_tier`
        // does — proving detection still works, at the right position,
        // when the file is delivered via genuine multi-push streaming
        // rather than MemStore's single write.
        let (layout, mem_store) = build_confirm_fixture(None);
        let mut files = mem_store.files;
        files[4][100] ^= 0xFF;
        let mut store = ChunkedStore {
            files,
            chunk_size: 4096,
        };

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.mismatches.len(), 1, "{:?}", evidence.mismatches);
        assert_eq!(evidence.mismatches[0].position, 4);
        assert_eq!(
            evidence.mismatches[0].kind,
            MismatchKind::ContentHashMismatch
        );
    }

    #[test]
    fn confirm_ignores_corruption_confined_to_the_padding_tail() {
        // The streaming content-file hash (issue #86) must hash only the
        // TRUE (unpadded) bytes the front index claims, exactly like the
        // old buffered `&bytes[..want_size]` slice it replaces — corruption
        // that lands only in the trailing block-padding region must never
        // surface as a ContentHashMismatch.
        // `confirm_detects_content_hash_mismatch_only_at_integrity_tier`
        // below only ever corrupts within the true region; this is the
        // complementary boundary case, proving the truncate-before-hash
        // contract holds under streaming, not just under whole-buffer
        // slicing.
        let (layout, mut store) = build_confirm_fixture(None);
        let true_len = layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .unwrap()
            .size_bytes
            .unwrap() as usize;
        assert!(
            store.files[4].len() > true_len,
            "fixture must actually be padded for this test to mean anything"
        );
        // Flip a byte well within the padding tail (past the true length).
        let pad_index = true_len + 1000;
        store.files[4][pad_index] ^= 0xFF;

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(
            evidence.mismatches,
            Vec::new(),
            "corruption confined to block padding must not be flagged: {:?}",
            evidence.mismatches
        );
    }

    // ── issue #234: which failures prove the MEDIUM is bad ──

    /// The classification ADR-0012's 2026-09-17 amendment ruled, pinned
    /// variant by variant.
    ///
    /// Spelled out one per line rather than derived from a helper: this is
    /// the list a CTO ratified, and a test that recomputed it from the same
    /// predicate under test would assert nothing. If a variant moves sides,
    /// this test is where that shows up as a deliberate edit.
    #[test]
    fn proves_medium_bad_classifies_every_kind_as_adr_0012_ruled() {
        let ratified: &[(MismatchKind, bool)] = &[
            // Medium evidence: the bytes on the tape are wrong or gone.
            (MismatchKind::ContentHashMismatch, true),
            (MismatchKind::FrontIndexDivergesFromSeal, true),
            (MismatchKind::FrontIndexInconsistent, true),
            (MismatchKind::NavigationDisagreement, true),
            // NOT medium evidence: "we could not read it today" is not "the
            // bytes are gone" (issue #239 for the content position), and an
            // absent seal is the normal unsealed signal.
            (MismatchKind::ContentUnreadable, false),
            (MismatchKind::FrontIndexUnreadable, false),
            (MismatchKind::SealUnreadable, false),
            // #420, `volume-format-v3.md` §6 step 3: the catalog and the
            // seal disagree about where the tape ended — "inconclusive
            // (never a quarantine)".
            (MismatchKind::EndedAfterDisagrees, false),
        ];
        for (kind, expected) in ratified {
            assert_eq!(
                kind.proves_medium_bad(),
                *expected,
                "{} is classified on the wrong side of ADR-0012's line",
                kind.label()
            );
        }

        // COMPLETENESS, so a future variant cannot slip through
        // unclassified. `slot` is exhaustive with no wildcard arm, exactly
        // like `proves_medium_bad` itself: a new variant fails to
        // COMPILE here (a new arm is required), a slot past `N` panics, and
        // a variant that has an arm but is missing from `ratified` above
        // fails the assertion. A green run therefore means every variant
        // that exists was ratified one line at a time.
        fn slot(kind: MismatchKind) -> usize {
            match kind {
                MismatchKind::SealUnreadable => 0,
                MismatchKind::FrontIndexUnreadable => 1,
                MismatchKind::FrontIndexInconsistent => 2,
                MismatchKind::FrontIndexDivergesFromSeal => 3,
                MismatchKind::NavigationDisagreement => 4,
                MismatchKind::ContentHashMismatch => 5,
                MismatchKind::ContentUnreadable => 6,
                MismatchKind::EndedAfterDisagrees => 7,
            }
        }
        const N: usize = 8;
        let mut covered = [false; N];
        for (kind, _) in ratified {
            covered[slot(*kind)] = true;
        }
        assert!(
            covered.iter().all(|c| *c),
            "every MismatchKind must be classified above, by hand: {covered:?}"
        );
    }

    fn mismatch_of(kind: MismatchKind) -> Mismatch {
        Mismatch {
            position: 3,
            kind,
            expected: "e".into(),
            actual: "a".into(),
        }
    }

    /// #420: an `ended_after_disagrees` withholds the quarantine verdict
    /// from the whole evidence, whatever else it holds, and keeps every
    /// mismatch. Without it, the same medium-proving mismatch is the
    /// verdict.
    #[test]
    fn an_ending_disagreement_withholds_the_medium_verdict_but_keeps_the_findings() {
        let mixed = Evidence {
            tier: Tier::Integrity,
            files_checked: 6,
            files_passed: 0,
            mismatches: vec![
                mismatch_of(MismatchKind::EndedAfterDisagrees),
                mismatch_of(MismatchKind::ContentHashMismatch),
                mismatch_of(MismatchKind::FrontIndexDivergesFromSeal),
            ],
        };
        assert!(mixed.ending_disagrees());
        assert!(!mixed.proves_medium_bad());
        assert!(mixed.medium_evidence().is_empty());
        assert_eq!(mixed.mismatches.len(), 3, "the findings stay");

        let without = Evidence {
            mismatches: mixed.mismatches[1..].to_vec(),
            ..mixed.clone()
        };
        assert!(!without.ending_disagrees());
        assert!(without.proves_medium_bad());
        assert_eq!(without.medium_evidence().len(), 2);
    }

    /// `Evidence`'s verdict is "ANY mismatch proves it", not "all of them" —
    /// a tape that is genuinely rotten does not stop being rotten because
    /// the seal was also unreadable.
    #[test]
    fn evidence_medium_verdict_is_any_not_all() {
        let clean = Evidence {
            tier: Tier::Integrity,
            files_checked: 6,
            files_passed: 0,
            mismatches: Vec::new(),
        };
        assert!(!clean.proves_medium_bad());
        assert!(clean.medium_evidence().is_empty());

        let drive_only = Evidence {
            tier: Tier::Integrity,
            files_checked: 2,
            files_passed: 0,
            mismatches: vec![
                mismatch_of(MismatchKind::SealUnreadable),
                mismatch_of(MismatchKind::FrontIndexUnreadable),
            ],
        };
        assert!(
            !drive_only.proves_medium_bad(),
            "read failures alone say nothing about the tape"
        );
        assert!(drive_only.medium_evidence().is_empty());

        let mixed = Evidence {
            tier: Tier::Integrity,
            files_checked: 6,
            files_passed: 0,
            mismatches: vec![
                mismatch_of(MismatchKind::SealUnreadable),
                mismatch_of(MismatchKind::ContentHashMismatch),
            ],
        };
        assert!(mixed.proves_medium_bad());
        let named = mixed.medium_evidence();
        assert_eq!(named.len(), 1, "only the medium-proving one is named");
        assert_eq!(named[0].kind, MismatchKind::ContentHashMismatch);
    }

    #[test]
    fn confirm_happy_path_has_zero_mismatches_at_integrity_tier() {
        let (layout, mut store) = build_confirm_fixture(None);
        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.tier, Tier::Integrity);
        assert_eq!(evidence.mismatches, Vec::new(), "{:?}", evidence.mismatches);
        // Seal + File 3 + the 4 remaining content files (id_thunk, guide,
        // restore_sh, slice) are all read during an Integrity pass.
        assert_eq!(evidence.files_checked, 6);
    }

    /// Review 15 #44: a file whose bytes hash right but whose position the
    /// Layout and the front index disagree about is one failed file, not a
    /// pass AND a failure: passed + failed never exceeds checked.
    #[test]
    fn a_hash_pass_at_a_disputed_position_counts_as_failed_only() {
        let (mut layout, mut store) = build_confirm_fixture(None);
        let slice = layout.entries.iter_mut().find(|e| e.position == 4).unwrap();
        slice.size_bytes = slice.size_bytes.map(|s| s + 1);
        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert!(
            evidence
                .mismatches
                .iter()
                .any(|m| m.position == 4 && m.kind == MismatchKind::NavigationDisagreement),
            "{:?}",
            evidence.mismatches
        );
        assert_eq!(evidence.files_checked, 6);
        let failed = crate::volume::verify::failed_files(&evidence);
        assert_eq!(failed, 1, "{:?}", evidence.mismatches);
        assert_eq!(evidence.files_passed, 5, "the disputed file is not a pass");
    }

    /// Issue #404: a signal stops the readback between content files with
    /// an `Err` — never a mismatch, which would read as evidence about the
    /// medium. Before this the walk read the whole tape regardless.
    #[test]
    fn confirm_stops_between_files_on_a_signal_and_records_no_mismatch() {
        let (layout, mut store) = build_confirm_fixture(None);
        crate::signal::interrupt_this_thread(true);
        let r = store.confirm(&layout, Tier::Integrity);
        crate::signal::interrupt_this_thread(false);
        match r {
            Err(crate::error::TapectlError::Interrupted(at)) => {
                assert!(at.contains("stopped reading the tape back"), "{at}")
            }
            other => panic!("expected an interruption, got {other:?}"),
        }
        // Positive control: the same walk unstopped passes.
        assert!(store
            .confirm(&layout, Tier::Integrity)
            .unwrap()
            .mismatches
            .is_empty());
    }

    #[test]
    fn confirm_happy_path_has_zero_mismatches_at_navigable_tier() {
        let (layout, mut store) = build_confirm_fixture(None);
        let evidence = store.confirm(&layout, Tier::Navigable).unwrap();
        assert_eq!(evidence.tier, Tier::Navigable);
        assert_eq!(evidence.mismatches, Vec::new(), "{:?}", evidence.mismatches);
        // Navigable only reads the seal marker and File 3.
        assert_eq!(evidence.files_checked, 2);
    }

    #[test]
    fn confirm_detects_content_hash_mismatch_only_at_integrity_tier() {
        let (layout, mut store) = build_confirm_fixture(None);
        // Flip a byte well within the slice's true (unpadded) region.
        store.files[4][100] ^= 0xFF;

        let nav = store.confirm(&layout, Tier::Navigable).unwrap();
        assert_eq!(
            nav.mismatches,
            Vec::new(),
            "navigable tier must not hash content: {:?}",
            nav.mismatches
        );

        let full = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(full.mismatches.len(), 1);
        assert_eq!(full.mismatches[0].position, 4);
        assert_eq!(full.mismatches[0].kind, MismatchKind::ContentHashMismatch);
    }

    /// ISSUE #239, producer mapping. The chain walk's three content-file
    /// failure paths used to raise ONE kind, classified medium-proving.
    /// Only the third is evidence about the medium, so only the third may
    /// still carry `ContentHashMismatch`.
    ///
    /// A `MemStore` whose read fails at one position — the partially failing
    /// drive that clears File 0, the seal marker and the front index and
    /// then faults on a slice.
    struct ReadFaultStore {
        inner: MemStore,
        fault_at: u32,
    }

    impl Store for ReadFaultStore {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            if position == self.fault_at {
                // The shape `TapeDevice::read_file_streaming` produces from
                // a kernel read error (`src/tape/ioctl.rs`).
                return Err(TapectlError::TapeIo(
                    "read: Input/output error (os error 5)".to_string(),
                ));
            }
            self.inner.read_file(position, sink)
        }
    }

    /// A `MemStore` whose file at `at` is a gigabyte of one byte — what
    /// `scripts/lto6-fill.sh` leaves where a small file belongs — streamed a
    /// mebibyte at a time and generated as it goes, so the test holds none of
    /// it. Like a tape read, it stops at the first chunk the sink refuses.
    /// `accepted` is every byte the sink took.
    struct HugeFileStore {
        inner: MemStore,
        at: u32,
        accepted: u64,
    }

    impl Store for HugeFileStore {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            if position != self.at {
                return self.inner.read_file(position, sink);
            }
            let chunk = vec![b'x'; 1024 * 1024];
            for _ in 0..1024 {
                sink.write_all(&chunk)
                    .map_err(|e| TapectlError::TapeIo(format!("sink write: {e}")))?;
                self.accepted += chunk.len() as u64;
            }
            Ok(self.accepted)
        }
    }

    /// Issue #400, bounded reads in the chain walk: a seal marker or a front
    /// index far larger than any real one is read no further than
    /// [`SMALL_FILE_CAP`] and is unreadable — inconclusive, not evidence
    /// against the medium. Both used to be read whole into a `Vec`.
    #[test]
    fn an_oversized_seal_or_front_index_is_read_no_further_than_the_cap() {
        for (kind, want) in [
            (ZoneKind::SealMarker, MismatchKind::SealUnreadable),
            (ZoneKind::FrontIndex, MismatchKind::FrontIndexUnreadable),
        ] {
            let (layout, mem) = build_confirm_fixture(None);
            let at = layout
                .entries
                .iter()
                .find(|e| std::mem::discriminant(&e.kind) == std::mem::discriminant(&kind))
                .unwrap()
                .position as u32;
            let mut store = HugeFileStore {
                inner: mem,
                at,
                accepted: 0,
            };
            for tier in [Tier::Navigable, Tier::Integrity] {
                store.accepted = 0;
                let evidence = store.confirm(&layout, tier).unwrap();
                assert!(
                    store.accepted <= SMALL_FILE_CAP,
                    "{want:?}/{tier:?}: the walk took {} bytes of the file at {at}",
                    store.accepted
                );
                let m = evidence
                    .mismatches
                    .iter()
                    .find(|m| m.position == at)
                    .unwrap_or_else(|| panic!("{want:?}/{tier:?}: {:?}", evidence.mismatches));
                assert_eq!(m.kind, want);
                assert!(m.actual.contains("larger than 16 MiB"), "{}", m.actual);
                assert!(!evidence.proves_medium_bad(), "{want:?}/{tier:?}");
            }
        }
    }

    #[test]
    fn a_content_read_error_is_content_unreadable_not_a_hash_mismatch() {
        let (layout, mem) = build_confirm_fixture(None);
        let mut store = ReadFaultStore {
            inner: mem,
            fault_at: 4,
        };

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.mismatches.len(), 1, "{:?}", evidence.mismatches);
        assert_eq!(evidence.mismatches[0].position, 4);
        assert_eq!(
            evidence.mismatches[0].kind,
            MismatchKind::ContentUnreadable,
            "no hash was ever computed, so this cannot be a hash mismatch"
        );
        assert!(
            !evidence.proves_medium_bad(),
            "a drive fault must not condemn the cartridge"
        );
        assert!(
            !evidence.mismatches[0].kind.compares_hashes(),
            "`expected`/`actual` are prose here, not sha256 hex"
        );
    }

    #[test]
    fn a_short_content_read_is_content_unreadable_not_a_hash_mismatch() {
        let (layout, mut store) = build_confirm_fixture(None);
        let true_len = layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .unwrap()
            .size_bytes
            .unwrap() as usize;
        // Fewer bytes come back than the front index claims, with the
        // claimed hash untouched so nothing else can be what failed.
        store.files[4].truncate(true_len - 1);

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.mismatches.len(), 1, "{:?}", evidence.mismatches);
        assert_eq!(evidence.mismatches[0].position, 4);
        assert_eq!(evidence.mismatches[0].kind, MismatchKind::ContentUnreadable);
        assert!(!evidence.proves_medium_bad());
    }

    /// The complement of the two above, and the guard on issue #234: a
    /// genuine hash disagreement keeps the medium-proving kind. Distinct
    /// from `confirm_detects_content_hash_mismatch_only_at_integrity_tier`
    /// in what it asserts — that one pins the tier gate, this one pins that
    /// the #239 split did not take the checksum case with it.
    #[test]
    fn a_genuine_hash_disagreement_still_proves_the_medium_is_bad() {
        let (layout, mut store) = build_confirm_fixture(None);
        store.files[4][100] ^= 0xFF;

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.mismatches.len(), 1, "{:?}", evidence.mismatches);
        assert_eq!(
            evidence.mismatches[0].kind,
            MismatchKind::ContentHashMismatch
        );
        assert!(evidence.proves_medium_bad());
        assert!(
            evidence.mismatches[0].kind.compares_hashes(),
            "both sides really are sha256 hex here"
        );
    }

    #[test]
    fn confirm_reports_unsealed_when_seal_file_is_absent() {
        let (layout, mut store) = build_confirm_fixture(None);
        store.files.pop(); // drop the seal marker entirely (position 5 gone)

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.files_checked, 0);
        assert_eq!(evidence.mismatches.len(), 1);
        assert_eq!(evidence.mismatches[0].kind, MismatchKind::SealUnreadable);
        assert_eq!(evidence.mismatches[0].position, 5);
    }

    #[test]
    fn confirm_reports_unsealed_when_seal_file_is_garbage() {
        let (layout, mut store) = build_confirm_fixture(None);
        store.files[5] = vec![0xFFu8; 100]; // present, but not parseable TOML

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(evidence.files_checked, 1, "the seal read itself succeeded");
        assert_eq!(evidence.mismatches.len(), 1);
        assert_eq!(evidence.mismatches[0].kind, MismatchKind::SealUnreadable);
    }

    #[test]
    fn confirm_detects_front_index_divergence_from_seal_binding() {
        let (layout, mut store) = build_confirm_fixture(Some(&"0".repeat(64)));
        let evidence = store.confirm(&layout, Tier::Navigable).unwrap();
        assert!(evidence
            .mismatches
            .iter()
            .any(|m| m.kind == MismatchKind::FrontIndexDivergesFromSeal));
    }

    #[test]
    fn confirm_surfaces_front_index_consistency_violations() {
        let (mut layout, mut store) = build_confirm_fixture(None);

        // Work from File 3's TRUE (unpadded) bytes — store.files[3] is the
        // block-padded tape buffer, and splicing text into the padded NUL
        // tail would corrupt the document instead of the intended entry
        // list. The Layout's own front-index entry carries the true length.
        let fi_true_len = layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
            .unwrap()
            .size_bytes
            .unwrap() as usize;
        let mut s = String::from_utf8(store.files[3][..fi_true_len].to_vec()).unwrap();

        // Duplicate the id_thunk [[files]] block: the document still parses
        // as valid TOML, but now claims position 0 twice — a §2.5 violation
        // the chain walk must surface as a mismatch, not a parse crash.
        let dup_start = s.find("[[files]]").unwrap();
        let dup_end = dup_start + s[dup_start..].find("\n\n[[files]]").unwrap();
        let block = s[dup_start..dup_end].to_string();
        s.push('\n');
        s.push_str(&block);
        let corrupted_true_bytes = s.into_bytes();
        let corrupted_len = corrupted_true_bytes.len() as u64;

        let mut padded = corrupted_true_bytes.clone();
        padded.resize(pad_to_blocks(corrupted_len, BS) as usize, 0);
        store.files[3] = padded;
        if let Some(e) = layout
            .entries
            .iter_mut()
            .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
        {
            e.size_bytes = Some(corrupted_len);
        }

        // Rebuild + re-store the seal marker bound to the corrupted File 3
        // so step 2 (the binding hash) passes and the walk actually reaches
        // the consistency check in step 3. Its own embedded copy must keep
        // §5's rules (S4: one entry per file, 0 to 5, self-consistent), or
        // the seal does not parse (S6) and the walk stops at step 1 — so the
        // inconsistency under test is File 3's alone.
        let new_hash = sha256_hex(&corrupted_true_bytes);
        let seal_true_bytes = crate::volume::session::fixture_seal("FIXT01", 5, &new_hash);
        let seal_len = seal_true_bytes.len() as u64;
        let mut seal_padded = seal_true_bytes;
        seal_padded.resize(pad_to_blocks(seal_len, BS) as usize, 0);
        store.files[5] = seal_padded;
        if let Some(e) = layout
            .entries
            .iter_mut()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
        {
            e.size_bytes = Some(seal_len);
        }

        let evidence = store.confirm(&layout, Tier::Navigable).unwrap();
        assert!(
            evidence
                .mismatches
                .iter()
                .any(|m| m.kind == MismatchKind::FrontIndexInconsistent),
            "{:?}",
            evidence.mismatches
        );

        // Issue #357: `actual` is what `volume verify` prints as "found" and
        // records in verification_results — the violation in words, never
        // Rust's `{:?}` (`PositionOutOfSequence { index: .., .. }`).
        let found: Vec<&str> = evidence
            .mismatches
            .iter()
            .filter(|m| m.kind == MismatchKind::FrontIndexInconsistent)
            .map(|m| m.actual.as_str())
            .collect();
        assert!(
            found.iter().any(|a| a.contains("claims position 0")),
            "the duplicated position-0 entry must be named in words: {found:?}"
        );
        for actual in &found {
            assert!(
                !actual.contains('{') && !actual.contains("PositionOutOfSequence"),
                "a consistency violation must not reach the operator as Debug output: {actual}"
            );
        }
    }

    #[test]
    fn confirm_errors_if_layout_lacks_a_seal_marker_entry() {
        let mut store = MemStore::new(4096);
        let layout = Layout {
            label: "X".into(),
            volume_uuid: "u".into(),
            media_type: "LTO-6".into(),
            block_size: 4096,
            budget: CapacityBudget {
                available_bytes: 1,
                reserve_bytes: 0,
                plan_bound_bytes: None,
                span_tail_from: None,
            },
            entries: vec![LayoutEntry {
                position: 0,
                kind: ZoneKind::IdThunk,
                size_bytes: Some(1),
                sha256: None,
                source: ContentSource::Generated,
            }],
        };
        assert!(store.confirm(&layout, Tier::Navigable).is_err());
    }

    #[test]
    fn confirm_errors_if_layout_lacks_a_front_index_entry() {
        let mut store = MemStore::new(4096);
        let layout = Layout {
            label: "X".into(),
            volume_uuid: "u".into(),
            media_type: "LTO-6".into(),
            block_size: 4096,
            budget: CapacityBudget {
                available_bytes: 1,
                reserve_bytes: 0,
                plan_bound_bytes: None,
                span_tail_from: None,
            },
            entries: vec![LayoutEntry {
                position: 0,
                kind: ZoneKind::SealMarker,
                size_bytes: Some(1),
                sha256: None,
                source: ContentSource::Generated,
            }],
        };
        assert!(store.confirm(&layout, Tier::Navigable).is_err());
    }

    // ── issue #389: TapeStore reads forward instead of rewinding per file ──
    //
    // Each test drives the REAL `TapeStore` (cursor, cross-check, confirm's
    // chain walk) over `tape::fake::FakeTape`, which logs every motion. The
    // open's own rewind is in the log, because `open_read` issues it: "one
    // rewind" for a restore means that one.

    use crate::tape::fake::{FakeTape, Op};

    /// A `TapeStore` over a fake tape holding `files`, as `open_read` leaves
    /// it: rewound, with that rewind logged.
    fn tape_over(files: Vec<Vec<u8>>) -> (TapeStore, FakeTape) {
        let fake = FakeTape::with_files(files, BS as usize);
        let store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        (store, fake)
    }

    /// `n` one-block files, file `i` filled with byte `i`.
    fn simple_tape(n: usize) -> (TapeStore, FakeTape) {
        tape_over((0..n).map(|i| vec![i as u8; BS as usize]).collect())
    }

    fn read_at(store: &mut TapeStore, position: u32) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        store.read_file(position, &mut out).map(|_| out)
    }

    #[test]
    fn the_cursor_plans_the_least_motion_and_rewinds_when_it_must() {
        use FileCursor::*;
        assert_eq!(AtStart(4).plan(4), Move::Stay);
        assert_eq!(AtStart(4).plan(7), Move::Forward(3));
        assert_eq!(AtStart(4).plan(2), Move::FromBot(2));
        assert_eq!(Within(4).plan(5), Move::Forward(1));
        assert_eq!(
            Within(4).plan(4),
            Move::FromBot(4),
            "a file half-read cannot be re-read without going back"
        );
        assert_eq!(Unknown.plan(0), Move::FromBot(0));
        assert_eq!(Unknown.plan(9), Move::FromBot(9));
    }

    #[test]
    fn only_a_read_that_delivered_bytes_and_crossed_the_filemark_is_trusted() {
        use FileCursor::*;
        assert_eq!(
            FileCursor::after_read(3, &Ok((BS, ReadEnd::Filemark))),
            AtStart(4)
        );
        assert_eq!(
            FileCursor::after_read(3, &Ok((10, ReadEnd::Stopped))),
            Within(3)
        );
        // Issue #327: zero bytes is a filemark-only file OR end of data.
        assert_eq!(
            FileCursor::after_read(3, &Ok((0, ReadEnd::Filemark))),
            Unknown
        );
        assert_eq!(
            FileCursor::after_read(3, &Ok((BS, ReadEnd::EndOfMedium))),
            Unknown
        );
        assert_eq!(
            FileCursor::after_read(3, &Err(TapectlError::TapeIo("read: EIO".into()))),
            Unknown
        );
    }

    #[test]
    fn ascending_reads_space_forward_and_never_rewind() {
        let (mut store, fake) = simple_tape(8);
        for position in [4, 5, 6] {
            let bytes = read_at(&mut store, position).unwrap();
            assert_eq!(bytes, vec![position as u8; BS as usize]);
        }
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(4),
                Op::Read(4),
                Op::Read(5),
                Op::Read(6)
            ]
        );
    }

    #[test]
    fn a_read_ahead_of_the_head_spaces_only_the_difference() {
        let (mut store, fake) = simple_tape(8);
        read_at(&mut store, 1).unwrap();
        assert_eq!(read_at(&mut store, 6).unwrap(), vec![6u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(1),
                Op::Read(1),
                Op::Space(4),
                Op::Read(6)
            ]
        );
    }

    #[test]
    fn a_read_behind_the_head_or_of_the_same_file_rewinds() {
        let (mut store, fake) = simple_tape(8);
        read_at(&mut store, 5).unwrap();
        assert_eq!(read_at(&mut store, 2).unwrap(), vec![2u8; BS as usize]);
        assert_eq!(read_at(&mut store, 2).unwrap(), vec![2u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(5),
                Op::Read(5),
                Op::Rewind,
                Op::Space(2),
                Op::Read(2),
                Op::Rewind,
                Op::Space(2),
                Op::Read(2),
            ]
        );
    }

    /// The acceptance criterion: after any read error the next read
    /// repositions from BOT. The failed read leaves the fake's head INSIDE
    /// file 4, so a store that trusted its cursor would hand back the rest
    /// of file 4 as file 5.
    #[test]
    fn after_a_read_error_the_next_read_repositions_from_bot() {
        let fake = FakeTape::with_files(
            (0..8).map(|i| vec![i as u8; 2 * BS as usize]).collect(),
            BS as usize,
        );
        fake.state().fail_reads_at = vec![4];
        let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();

        assert!(read_at(&mut store, 4).is_err());
        assert_eq!(read_at(&mut store, 5).unwrap(), vec![5u8; 2 * BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(4),
                Op::Read(4),
                Op::Rewind,
                Op::Space(5),
                Op::Read(5),
            ]
        );
    }

    /// Issue #416 item 12: the store's own count of its commands is the
    /// fake's log of them, motion for motion, past every kind of read and
    /// a failed space (st counts a command that failed); the open's rewind
    /// is before the count. `tests/mhvtl_motions.rs` holds the same count to
    /// the kernel's on a real st device.
    #[test]
    fn the_store_counts_every_command_it_issues() {
        let (mut store, fake) = simple_tape(6);
        for p in 0..6 {
            read_at(&mut store, p).unwrap();
        }
        read_at(&mut store, 2).unwrap();
        store.read_file_head(4, 16, &mut Vec::new()).unwrap();
        read_at(&mut store, 5).unwrap();
        assert!(read_at(&mut store, 9).is_err());
        read_at(&mut store, 0).unwrap();
        store.execute(&mut &[7u8; 10][..], 10, false).unwrap();
        store.execute(&mut &[8u8; 10][..], 10, true).unwrap();

        let m = store.motions();
        let writes = fake
            .ops()
            .iter()
            .filter(|op| matches!(op, Op::Write(_)))
            .count();
        assert_eq!(m.rewinds as usize, fake.rewinds() - 1, "{:?}", fake.ops());
        assert_eq!(m.spaces as usize, fake.spaces(), "{:?}", fake.ops());
        assert_eq!(m.filemarks as usize, writes);
        assert_eq!(writes, 2, "positive control: both writes reached the fake");
        assert!(m.rewinds >= 2 && m.spaces >= 3, "{m:?}");
        assert_eq!(m.commands(), m.rewinds + m.spaces + m.filemarks);
        assert!(m.status_reads > 0, "the cursor was cross-checked: {m:?}");
    }

    #[test]
    fn after_a_failed_space_the_next_read_repositions_from_bot() {
        let (mut store, fake) = simple_tape(4);
        assert!(
            read_at(&mut store, 9).is_err(),
            "no file 9 on a 4-file tape"
        );
        assert_eq!(read_at(&mut store, 1).unwrap(), vec![1u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(9),
                Op::Rewind,
                Op::Space(1),
                Op::Read(1)
            ]
        );
    }

    /// A read that returns nothing is a filemark-only file or end of data,
    /// and only a rewind tells them apart (issue #327). Reading one past the
    /// end then must fail exactly as it did before #389 — a space past end
    /// of data — not return "nothing" again from a guessed position.
    #[test]
    fn a_read_that_returns_nothing_forgets_the_position() {
        let (mut store, fake) = simple_tape(3);
        assert_eq!(read_at(&mut store, 3).unwrap(), Vec::<u8>::new());
        assert!(read_at(&mut store, 4).is_err());
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(3),
                Op::Read(3),
                Op::Rewind,
                Op::Space(4)
            ]
        );
    }

    #[test]
    fn a_head_read_leaves_the_head_inside_the_file() {
        let (mut store, fake) = tape_over(
            (0..8)
                .map(|i| vec![i as u8; 3 * BS as usize])
                .collect::<Vec<_>>(),
        );
        let mut head = Vec::new();
        assert_eq!(store.read_file_head(2, 10, &mut head).unwrap(), 10);
        // Forward from inside file 2: one filemark, not a rewind.
        assert_eq!(read_at(&mut store, 3).unwrap(), vec![3u8; 3 * BS as usize]);
        // A second head read of the same file cannot be served from inside it.
        store.read_file_head(5, 10, &mut Vec::new()).unwrap();
        store.read_file_head(5, 10, &mut Vec::new()).unwrap();
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(2),
                Op::ReadHead(2),
                Op::Space(1),
                Op::Read(3),
                Op::Space(1),
                Op::ReadHead(5),
                Op::Rewind,
                Op::Space(5),
                Op::ReadHead(5),
            ]
        );
    }

    /// The other half of the `read_file_head` edge: a file shorter than the
    /// budget is read to its filemark, so the head is already at the next
    /// file and spacing one more would skip it.
    #[test]
    fn a_head_read_that_crosses_the_filemark_is_at_the_next_file() {
        let (mut store, fake) = simple_tape(6);
        let n = store.read_file_head(2, 4 * BS, &mut Vec::new()).unwrap();
        assert_eq!(n, BS);
        assert_eq!(read_at(&mut store, 3).unwrap(), vec![3u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![Op::Rewind, Op::Space(2), Op::ReadHead(2), Op::Read(3)]
        );
    }

    /// Something other than this store moved the tape: st's count no longer
    /// matches the cursor, so the cursor is not trusted.
    #[test]
    fn a_cursor_the_st_driver_disagrees_with_is_not_trusted() {
        let (mut store, fake) = simple_tape(8);
        read_at(&mut store, 2).unwrap();
        fake.state().head = (6, 0);
        assert_eq!(read_at(&mut store, 3).unwrap(), vec![3u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(2),
                Op::Read(2),
                Op::Rewind,
                Op::Space(3),
                Op::Read(3),
            ]
        );
    }

    #[test]
    fn a_write_forgets_the_position_and_resume_positioning_always_rewinds() {
        let (mut store, fake) = simple_tape(3);
        read_at(&mut store, 2).unwrap();
        // Already at file 3 by the cursor, and still a rewind + space: this
        // positions a WRITE and is kept exactly as before.
        store.reposition_for_resume(3).unwrap();
        store
            .execute(&mut Cursor::new(vec![9u8; 10]), 10, false)
            .unwrap();
        assert_eq!(read_at(&mut store, 3).unwrap()[..10], [9u8; 10]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(2),
                Op::Read(2),
                Op::Rewind,
                Op::Space(3),
                Op::Write(3),
                Op::Rewind,
                Op::Space(3),
                Op::Read(3),
            ]
        );
    }

    /// THE acceptance test for confirm: a full Integrity confirm of an
    /// N-file layout on a freshly opened tape is the open's rewind, one
    /// space to the seal marker, one rewind, and a single forward pass —
    /// two rewinds, no other motion — and it reaches the verdict the
    /// position-addressed `MemStore` reaches on the same bytes.
    #[test]
    fn an_integrity_confirm_is_one_locate_to_the_seal_then_one_forward_pass() {
        const SLICES: usize = 12;
        let (layout, mut mem) = build_confirm_fixture_with(None, SLICES);
        let seal = 4 + SLICES as u32;
        let want = mem.confirm(&layout, Tier::Integrity).unwrap();
        assert!(want.mismatches.is_empty(), "{:?}", want.mismatches);
        assert_eq!(want.files_checked, seal + 1);

        let (mut store, fake) = tape_over(mem.files.clone());
        let got = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(got, want, "the cursor must not change the verdict");

        let mut expected = vec![Op::Rewind, Op::Space(seal), Op::Read(seal), Op::Rewind];
        expected.extend((0..seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
        assert_eq!(fake.rewinds(), 2);
        assert_eq!(fake.spaces(), 1);
    }

    /// Seal first straight after the writes: the writes leave the cursor
    /// unknown, so the seal read rewinds too — two rewinds and a locate out
    /// to the seal, which is why the write session reads it last (#397).
    #[test]
    fn a_seal_first_confirm_straight_after_the_writes_rewinds_twice() {
        let (layout, mem) = build_confirm_fixture_with(None, 8);
        let seal = 4 + 8;
        let (mut store, fake) = tape_over(Vec::new());
        for file in &mem.files {
            store
                .execute(&mut Cursor::new(file.clone()), file.len() as u64, false)
                .unwrap();
        }
        fake.clear_ops();

        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        assert!(evidence.mismatches.is_empty(), "{:?}", evidence.mismatches);
        let mut expected = vec![Op::Rewind, Op::Space(seal), Op::Read(seal), Op::Rewind];
        expected.extend((0..seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
    }

    /// Issue #397: seal last straight after the writes is one rewind and one
    /// forward pass that ends on the seal — no locate out to it.
    #[test]
    fn a_seal_last_confirm_straight_after_the_writes_is_one_forward_pass() {
        let (layout, mem) = build_confirm_fixture_with(None, 8);
        let seal = 4 + 8;
        let (mut store, fake) = tape_over(Vec::new());
        for file in &mem.files {
            store
                .execute(&mut Cursor::new(file.clone()), file.len() as u64, false)
                .unwrap();
        }
        fake.clear_ops();

        let plan = ConfirmPlan::new(Tier::Integrity).with_order(ReadOrder::SealLast);
        let evidence = store.confirm_with(&layout, plan).unwrap();
        assert!(evidence.mismatches.is_empty(), "{:?}", evidence.mismatches);
        assert_eq!(evidence.files_checked, seal + 1);
        let mut expected = vec![Op::Rewind];
        expected.extend((0..=seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
    }

    /// Issue #397: the navigable tier reads File 3 and then spaces forward
    /// to the seal — the open's rewind and two forward spaces, whatever
    /// order is asked for (before: a locate to the seal, then a rewind back
    /// to File 3).
    #[test]
    fn a_navigable_confirm_reads_file_3_then_the_seal() {
        let (layout, mem) = build_confirm_fixture_with(None, 5);
        let seal = 4 + 5;
        for order in [ReadOrder::SealFirst, ReadOrder::SealLast] {
            let (mut store, fake) = tape_over(mem.files.clone());
            let plan = ConfirmPlan::new(Tier::Navigable).with_order(order);
            let evidence = store.confirm_with(&layout, plan).unwrap();
            assert!(evidence.mismatches.is_empty(), "{:?}", evidence.mismatches);
            assert_eq!(evidence.files_checked, 2);
            assert_eq!(
                fake.ops(),
                vec![
                    Op::Rewind,
                    Op::Space(3),
                    Op::Read(3),
                    Op::Space(seal - 4),
                    Op::Read(seal),
                ],
                "{order:?}"
            );
            assert_eq!(fake.rewinds(), 1);
        }
    }

    // ── issue #410: an interrupted full readback is continued, not redone ──

    /// Run a full readback of `files` (seal last, as after a write) that is
    /// stopped by a signal once `stop_after` has been read back clean;
    /// returns what it checkpointed.
    fn interrupted_readback(layout: &Layout, files: &[Vec<u8>], stop_after: u32) -> Checkpoints {
        let seen = std::cell::RefCell::new(Vec::<(u32, String, String)>::new());
        let record = |c: Checkpoint<'_>| {
            seen.borrow_mut().push((
                c.position,
                c.sha256.to_string(),
                c.front_index_sha256.to_string(),
            ));
            if c.position == stop_after {
                crate::signal::interrupt_this_thread(true);
            }
        };
        let (mut store, _fake) = tape_over(files.to_vec());
        let plan = ConfirmPlan::new(Tier::Integrity)
            .with_order(ReadOrder::SealLast)
            .checkpointing(&record);
        let r = store.confirm_with(layout, plan);
        crate::signal::interrupt_this_thread(false);
        assert!(
            matches!(r, Err(TapectlError::Interrupted(_))),
            "the first readback must stop on the signal: {r:?}"
        );
        let seen = seen.into_inner();
        Checkpoints {
            front_index_sha256: seen[0].2.clone(),
            passed: seen.into_iter().map(|(p, sha, _)| (p, sha)).collect(),
        }
    }

    /// THE acceptance test for #410: interrupted after file k of N, the
    /// resumed readback reads only File 3, the files after k and the seal —
    /// one rewind (the open's), File 3, one forward space over what was
    /// already read — reaches the verdict an uninterrupted run reaches, and
    /// reports every file again so a second interruption keeps them.
    #[test]
    fn a_resumed_full_readback_reads_only_file_3_the_seal_and_what_is_left() {
        const SLICES: usize = 6;
        let (layout, mem) = build_confirm_fixture_with(None, SLICES);
        let seal = 4 + SLICES as u32;
        let k = 5; // the second slice
        let checkpoints = interrupted_readback(&layout, &mem.files, k);
        let mut got: Vec<u32> = checkpoints.passed.keys().copied().collect();
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2, 4, 5], "checkpointed as it went");

        let (mut fresh, _) = tape_over(mem.files.clone());
        let want = fresh
            .confirm_with(
                &layout,
                ConfirmPlan::new(Tier::Integrity).with_order(ReadOrder::SealLast),
            )
            .unwrap();
        assert!(want.mismatches.is_empty(), "{:?}", want.mismatches);

        let reported = std::cell::RefCell::new(Vec::new());
        let record = |c: Checkpoint<'_>| reported.borrow_mut().push(c.position);
        let (mut store, fake) = tape_over(mem.files.clone());
        let plan = ConfirmPlan::new(Tier::Integrity)
            .with_order(ReadOrder::SealLast)
            .resuming(Some(&checkpoints))
            .checkpointing(&record);
        let resumed = store.confirm_with(&layout, plan).unwrap();
        assert_eq!(resumed, want, "the same verdict as an uninterrupted run");

        let mut expected = vec![Op::Rewind, Op::Space(3), Op::Read(3), Op::Space(k + 1 - 4)];
        expected.extend((k + 1..=seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
        let mut every: Vec<u32> = (0..seal).filter(|p| *p != 3).collect();
        every.sort_unstable();
        let mut reported = reported.into_inner();
        reported.sort_unstable();
        assert_eq!(reported, every, "skipped files are reported again");
    }

    /// The checkpoints stand only for the front index they were taken
    /// against: a File 3 that hashes differently now (another tape, or the
    /// same one rewritten) voids them, and everything is read again.
    #[test]
    fn checkpoints_from_another_front_index_are_not_honoured() {
        let (layout, mem) = build_confirm_fixture_with(None, 3);
        let seal = 4 + 3;
        let mut checkpoints = interrupted_readback(&layout, &mem.files, 4);
        checkpoints.front_index_sha256 = "0".repeat(64);

        let (mut store, fake) = tape_over(mem.files.clone());
        let plan = ConfirmPlan::new(Tier::Integrity)
            .with_order(ReadOrder::SealLast)
            .resuming(Some(&checkpoints));
        let evidence = store.confirm_with(&layout, plan).unwrap();
        assert!(evidence.mismatches.is_empty(), "{:?}", evidence.mismatches);
        assert_eq!(evidence.files_checked, seal + 1);
        // Files 0-2 were left out of the pass ahead of File 3 on the
        // checkpoints' word, so step 4 goes back for them: one rewind more.
        let ops = fake.ops();
        for p in 0..=seal {
            assert!(ops.contains(&Op::Read(p)), "file {p} read: {ops:?}");
        }
    }

    /// A slice that checkpointed clean but matches another claim now is
    /// read again: the skip is per claim, not per position.
    #[test]
    fn a_checkpoint_for_a_different_claim_is_read_again() {
        let (layout, mem) = build_confirm_fixture_with(None, 3);
        let mut checkpoints = interrupted_readback(&layout, &mem.files, 5);
        checkpoints.passed.insert(5, "f".repeat(64));
        let (mut store, fake) = tape_over(mem.files.clone());
        let plan = ConfirmPlan::new(Tier::Integrity)
            .with_order(ReadOrder::SealLast)
            .resuming(Some(&checkpoints));
        assert!(store
            .confirm_with(&layout, plan)
            .unwrap()
            .mismatches
            .is_empty());
        assert!(fake.ops().contains(&Op::Read(5)), "{:?}", fake.ops());
        assert!(!fake.ops().contains(&Op::Read(4)), "{:?}", fake.ops());
    }

    /// Review 15 delta w1-tape-3 (= w2-core-3), #44's residual on the resume
    /// arm: a checkpoint at a position the Layout diff disputes (left by an
    /// earlier readback against a catalog layout that agreed) counts as one
    /// failed file, never also a pass, and is not checkpointed again.
    #[test]
    fn a_resumed_checkpoint_at_a_disputed_position_counts_as_failed_only() {
        let (layout, mem) = build_confirm_fixture_with(None, 3);
        let checkpoints = interrupted_readback(&layout, &mem.files, 5);
        assert!(
            checkpoints.passed.contains_key(&4),
            "positive control: position 4 was checkpointed clean"
        );
        let mut disputed = layout.clone();
        let slice = disputed
            .entries
            .iter_mut()
            .find(|e| e.position == 4)
            .unwrap();
        slice.size_bytes = slice.size_bytes.map(|s| s + 1);

        let reported = std::cell::RefCell::new(Vec::new());
        let record = |c: Checkpoint<'_>| reported.borrow_mut().push(c.position);
        let (mut store, _fake) = tape_over(mem.files.clone());
        let plan = ConfirmPlan::new(Tier::Integrity)
            .with_order(ReadOrder::SealLast)
            .resuming(Some(&checkpoints))
            .checkpointing(&record);
        let evidence = store.confirm_with(&disputed, plan).unwrap();
        assert!(
            evidence
                .mismatches
                .iter()
                .any(|m| m.position == 4 && m.kind == MismatchKind::NavigationDisagreement),
            "{:?}",
            evidence.mismatches
        );
        let failed = crate::volume::verify::failed_files(&evidence);
        assert_eq!(failed, 1, "{:?}", evidence.mismatches);
        assert_eq!(
            evidence.files_passed as usize + failed,
            evidence.files_checked as usize,
            "passed + failed never exceeds checked"
        );
        assert!(
            !reported.borrow().contains(&4),
            "a disputed checkpoint is not recorded again: {:?}",
            reported.borrow()
        );
        assert!(
            reported.borrow().contains(&5),
            "positive control: an undisputed one is: {:?}",
            reported.borrow()
        );
    }

    /// Issue #397's other acceptance criterion: the read order changes the
    /// motion, never the verdict. Every shape of failure the walk knows —
    /// no seal, a garbage seal, a seal bound to another index, an index
    /// that contradicts itself or the Layout, a corrupt slice, a corrupt
    /// front-zone file, a read fault — gives the identical `Evidence`
    /// (mismatch kinds, order, text, `files_checked`) seal first and seal
    /// last, at both tiers, on the position-addressed `MemStore` and on the
    /// fake tape alike.
    #[test]
    fn the_read_order_never_changes_the_verdict() {
        type Damage = fn(&mut Layout, &mut MemStore);
        let cases: Vec<(&str, Option<&str>, Damage)> = vec![
            ("clean", None, |_, _| {}),
            ("seal absent", None, |_, s| {
                s.files.pop();
            }),
            ("seal garbage", None, |_, s| {
                let last = s.files.len() - 1;
                s.files[last] = vec![0xFFu8; BS as usize];
            }),
            ("seal bound elsewhere", Some("0000"), |_, _| {}),
            ("slice corrupt", None, |_, s| s.files[5][100] ^= 0xFF),
            ("guide corrupt", None, |_, s| s.files[1][3] ^= 0xFF),
            ("index unparseable", None, |_, s| s.files[3][0] = b'['),
            ("layout disagrees", None, |l, _| {
                l.entries[4].size_bytes = Some(7);
            }),
            ("seal and slice both bad", None, |_, s| {
                s.files[5][100] ^= 0xFF;
                let last = s.files.len() - 1;
                s.files[last] = vec![0u8; BS as usize];
            }),
        ];
        for (name, seal_override, damage) in cases {
            let bound = seal_override.map(|h| h.repeat(16));
            let (mut layout, mut mem) = build_confirm_fixture_with(bound.as_deref(), 3);
            damage(&mut layout, &mut mem);
            for tier in [Tier::Navigable, Tier::Integrity] {
                let first = ConfirmPlan::new(tier);
                let last = first.with_order(ReadOrder::SealLast);
                let want = mem.confirm_with(&layout, first).unwrap();
                assert_eq!(
                    mem.confirm_with(&layout, last).unwrap(),
                    want,
                    "{name}, {tier:?}: MemStore"
                );
                // The fake tape compared with itself: an absent seal reads
                // as "nothing" at end of data there, not as a failed read
                // (issue #327), so its verdict differs from MemStore's by
                // design — but never between the two orders.
                let on_tape = |plan| {
                    let (mut store, _fake) = tape_over(mem.files.clone());
                    store.confirm_with(&layout, plan).unwrap()
                };
                assert_eq!(on_tape(last), on_tape(first), "{name}, {tier:?}: fake tape");
            }
        }
    }

    /// The files held ahead of File 3 are judged in step 4, in the front
    /// index's order, exactly as reading them there would: a corrupt system
    /// guide and a corrupt slice give the two mismatches in position order,
    /// both counted as checked, on `MemStore` and on a tape alike.
    #[test]
    fn files_held_ahead_of_the_index_are_judged_as_if_read_in_step_4() {
        let (layout, mut mem) = build_confirm_fixture_with(None, 3);
        mem.files[1][3] ^= 0xFF; // the system guide, inside its true bytes
        mem.files[5][100] ^= 0xFF; // the second slice
        let evidence = mem.confirm(&layout, Tier::Integrity).unwrap();
        let found: Vec<(u32, MismatchKind)> = evidence
            .mismatches
            .iter()
            .map(|m| (m.position, m.kind))
            .collect();
        assert_eq!(
            found,
            vec![
                (1, MismatchKind::ContentHashMismatch),
                (5, MismatchKind::ContentHashMismatch),
            ]
        );
        // Seal + File 3 + Files 0..2 + three slices: a mismatch was read.
        assert_eq!(evidence.files_checked, 8);

        let (mut store, _fake) = tape_over(mem.files.clone());
        assert_eq!(store.confirm(&layout, Tier::Integrity).unwrap(), evidence);
    }

    /// A drive fault on a file held ahead of File 3 is `ContentUnreadable`
    /// at that file — the same evidence a position-addressed store reports
    /// — and the read after the fault (File 3) repositions from BOT.
    #[test]
    fn a_fault_ahead_of_the_index_is_content_unreadable_and_the_next_read_rewinds() {
        let (layout, mem) = build_confirm_fixture_with(None, 2);
        let seal = 4 + 2;
        let want = ReadFaultStore {
            inner: MemStore {
                files: mem.files.clone(),
                syncs: mem.syncs.clone(),
                ..MemStore::new(BS as usize)
            },
            fault_at: 2,
        }
        .confirm(&layout, Tier::Integrity)
        .unwrap();
        assert_eq!(want.mismatches.len(), 1, "{:?}", want.mismatches);
        assert_eq!(want.mismatches[0].position, 2);
        assert_eq!(want.mismatches[0].kind, MismatchKind::ContentUnreadable);

        let (mut store, fake) = tape_over(mem.files);
        fake.state().fail_reads_at = vec![2];
        let got = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(got, want);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(seal),
                Op::Read(seal),
                Op::Rewind,
                Op::Read(0),
                Op::Read(1),
                Op::Read(2),
                Op::Rewind,
                Op::Space(3),
                Op::Read(3),
                Op::Read(4),
                Op::Read(5),
            ]
        );
    }

    /// An unsealed tape still stops at the seal, before anything else is
    /// read: the precedence gate comes first, as it always did.
    #[test]
    fn an_unsealed_tape_is_reported_from_the_seal_read_alone() {
        let (layout, mut mem) = build_confirm_fixture_with(None, 2);
        let seal = 4 + 2;
        mem.files.pop();
        let (mut store, fake) = tape_over(mem.files);
        let evidence = store.confirm(&layout, Tier::Integrity).unwrap();
        // The seal position is end of data here, and a read at end of data
        // returns nothing rather than failing — so the seal "read", and
        // fails to parse, as it does on a real drive.
        assert_eq!(evidence.files_checked, 1);
        assert_eq!(evidence.mismatches.len(), 1);
        assert_eq!(evidence.mismatches[0].kind, MismatchKind::SealUnreadable);
        assert_eq!(
            fake.ops(),
            vec![Op::Rewind, Op::Space(seal), Op::Read(seal)]
        );
    }

    // ── issue #390: TapeStore's reads run on their own thread ──

    /// Corruption is still found through the pipelined tape read: a flipped
    /// byte deep inside a slice is a `ContentHashMismatch` at its position —
    /// the verdict the position-addressed MemStore reaches on the same bytes
    /// — and the motion is still the single forward pass. The fake tape's
    /// blocks are 64 KiB here, so each slice crosses several of the read
    /// queue's buffers and the hash must see every one, in order.
    #[test]
    fn a_pipelined_confirm_still_finds_a_corrupted_slice() {
        const SLICES: usize = 3;
        const SMALL_BLOCK: usize = 64 * 1024;
        let (layout, mut mem) = build_confirm_fixture_with(None, SLICES);
        let seal = 4 + SLICES as u32;
        let tape = |files: Vec<Vec<u8>>| {
            let fake = FakeTape::with_files(files, SMALL_BLOCK);
            let store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
            (store, fake)
        };

        let (mut store, _) = tape(mem.files.clone());
        assert_eq!(store.pool.chunk(), SMALL_BLOCK);
        let clean = store.confirm(&layout, Tier::Integrity).unwrap();
        assert!(clean.mismatches.is_empty(), "{:?}", clean.mismatches);

        // 300,000-byte slices: this byte is in the slice's fourth block.
        mem.files[5][200_000] ^= 0xFF;
        let want = mem.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(want.mismatches.len(), 1, "{:?}", want.mismatches);
        assert_eq!(want.mismatches[0].kind, MismatchKind::ContentHashMismatch);
        assert_eq!(want.mismatches[0].position, 5);

        let (mut store, fake) = tape(mem.files.clone());
        let got = store.confirm(&layout, Tier::Integrity).unwrap();
        assert_eq!(got, want);
        let mut expected = vec![Op::Rewind, Op::Space(seal), Op::Read(seal), Op::Rewind];
        expected.extend((0..seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
    }

    /// A sink that fails partway through a multi-block file stops the
    /// read, reports the sink's own error as before, and leaves the cursor
    /// unknown — the tape read stopped inside the file — so the next read
    /// rewinds rather than trusting a head the read thread moved.
    #[test]
    fn a_sink_that_fails_mid_read_leaves_the_position_unknown() {
        struct FailsAfter(usize);
        impl Write for FailsAfter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::from_raw_os_error(28));
                }
                self.0 -= 1;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        // A two-buffer queue and an eight-block file: the read cannot finish
        // before the sink fails (the production queue is 512 blocks; the
        // mechanism is the same).
        let (mut store, fake) = tape_over(vec![
            vec![0u8; BS as usize],
            vec![1u8; 8 * BS as usize],
            vec![2u8; BS as usize],
        ]);
        store.pool = BufferPool::new(BS as usize, 2);
        let err = store
            .read_file(1, &mut FailsAfter(1))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sink write: ") && err.contains("os error 28"),
            "the sink's own error, as before: {err}"
        );
        assert_eq!(
            store.cursor,
            FileCursor::Unknown,
            "the tape read stopped inside the file"
        );
        assert_eq!(read_at(&mut store, 2).unwrap(), vec![2u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(1),
                Op::Read(1),
                Op::Rewind,
                Op::Space(2),
                Op::Read(2)
            ]
        );
    }

    /// The other order: the tape read crosses the filemark before the sink
    /// fails on the last block. The read still fails, with the sink's error
    /// — but the head is truthfully at the next file, so the next read there
    /// moves nothing. (Before #390 the sink failing stopped the tape read
    /// itself short of the filemark, so the position was always lost.)
    #[test]
    fn a_sink_that_fails_after_the_filemark_leaves_the_head_known() {
        struct Fails;
        impl Write for Fails {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(28))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (mut store, fake) = simple_tape(3);
        // A one-block file: the tape read hands its only block to the queue
        // and reaches the filemark before the sink can refuse that block.
        assert!(store.read_file(1, &mut Fails).is_err());
        assert_eq!(store.cursor, FileCursor::AtStart(2));
        assert_eq!(read_at(&mut store, 2).unwrap(), vec![2u8; BS as usize]);
        assert_eq!(
            fake.ops(),
            vec![Op::Rewind, Op::Space(1), Op::Read(1), Op::Read(2)]
        );
    }

    /// The read queue is the bound, in tape blocks, allocated only as reads
    /// need it — and a whole read, however long, passes through it.
    #[test]
    fn the_tape_stores_read_queue_is_the_pipeline_bound() {
        let blocks = 6;
        let (mut store, _fake) = tape_over(vec![vec![9u8; blocks * BS as usize]]);
        assert_eq!(store.pool.chunk(), BS as usize);
        assert_eq!(store.pool.capacity_bytes(), pipeline::QUEUE_BYTES);
        assert_eq!(store.pool.allocated(), 0);
        assert_eq!(
            read_at(&mut store, 0).unwrap(),
            vec![9u8; blocks * BS as usize]
        );
        assert!(store.pool.allocated() <= blocks);
    }

    // ── #420: the chain walk takes the ending (`volume-format-v3.md` §5,
    // §5.1, §6; ADR-0012 item 114) ──

    mod short_ending {
        use super::*;
        use crate::volume::layout::generate_short_seal_marker;

        /// Small blocks, so a slice is several of them.
        const SBS: usize = 4096;
        const LABEL: &str = "SHORT01";
        /// Four data slices at 4..=7; the seal is planned at 8.
        const SLICES: usize = 4;
        const M: u32 = 4 + SLICES as u32;
        /// Where these tests' short tapes end: two slices before M-1.
        const K: u32 = 5;

        /// A planned tape: the Layout, every file's true bytes before the
        /// seal, and the seal's embedded copy (File 3 filled in).
        struct Planned {
            layout: Layout,
            files: Vec<Vec<u8>>,
            fi_hash: String,
            seal_files: Vec<FrontIndexFile>,
        }

        /// Files 0-2, File 3, [`SLICES`] data slices of three blocks less a
        /// little whose every block's bytes differ (so a block written twice
        /// changes the file's hash), and the seal planned at [`M`].
        fn planned() -> Planned {
            let mut files: Vec<Vec<u8>> = vec![
                b"ID THUNK".to_vec(),
                b"SYSTEM GUIDE".to_vec(),
                b"#!/bin/sh\n".to_vec(),
            ];
            let slices: Vec<Vec<u8>> = (0..SLICES)
                .map(|i| {
                    (0..3 * SBS - 100)
                        .map(|o| (o / SBS + 7 * i + 1) as u8)
                        .collect()
                })
                .collect();
            let kinds = ["id_thunk", "system_guide", "restore_sh"];
            let mut fi_files: Vec<FrontIndexFile> = files
                .iter()
                .enumerate()
                .map(|(i, f)| FrontIndexFile {
                    position: i as i32,
                    type_label: kinds[i],
                    size_bytes: Some(f.len() as u64),
                    sha256_encrypted: Some(sha256_hex(f)),
                })
                .collect();
            fi_files.push(FrontIndexFile {
                position: 3,
                type_label: "front_index",
                size_bytes: None,
                sha256_encrypted: None,
            });
            for (i, s) in slices.iter().enumerate() {
                fi_files.push(FrontIndexFile {
                    position: 4 + i as i32,
                    type_label: "data_slice",
                    size_bytes: Some(s.len() as u64),
                    sha256_encrypted: Some(sha256_hex(s)),
                });
            }
            fi_files.push(FrontIndexFile {
                position: M as i32,
                type_label: "seal_marker",
                size_bytes: None,
                sha256_encrypted: None,
            });
            let fi_bytes = generate_front_index(LABEL, &fi_files).into_bytes();
            let fi_hash = sha256_hex(&fi_bytes);
            let mut seal_files = fi_files.clone();
            seal_files[3].size_bytes = Some(fi_bytes.len() as u64);
            seal_files[3].sha256_encrypted = Some(fi_hash.clone());
            let placeholder =
                generate_seal_marker(LABEL, M as i32 + 1, &fi_hash, &seal_files).into_bytes();
            files.push(fi_bytes);
            files.extend(slices);

            let mut entries: Vec<LayoutEntry> = files
                .iter()
                .enumerate()
                .map(|(i, f)| LayoutEntry {
                    position: i as i32,
                    kind: match i {
                        0 => ZoneKind::IdThunk,
                        1 => ZoneKind::SystemGuide,
                        2 => ZoneKind::RestoreSh,
                        3 => ZoneKind::FrontIndex,
                        _ => ZoneKind::Slice {
                            stage_slice_id: i as i64,
                        },
                    },
                    size_bytes: Some(f.len() as u64),
                    sha256: Some(sha256_hex(f)),
                    source: ContentSource::Generated,
                })
                .collect();
            entries.push(LayoutEntry {
                position: M as i32,
                kind: ZoneKind::SealMarker,
                size_bytes: Some(placeholder.len() as u64),
                sha256: None,
                source: ContentSource::Generated,
            });
            Planned {
                layout: Layout {
                    label: LABEL.into(),
                    volume_uuid: "uuid-short".into(),
                    media_type: "LTO-6".into(),
                    block_size: SBS as u64,
                    budget: CapacityBudget {
                        available_bytes: 1000 * SBS as u64,
                        reserve_bytes: SBS as u64,
                        plan_bound_bytes: None,
                        span_tail_from: None,
                    },
                    entries,
                },
                files,
                fi_hash,
                seal_files,
            }
        }

        impl Planned {
            /// The seal a 1.6.0 writer puts after `ended_after`: short at
            /// `ended_after + 1`, or full at M when it is M-1.
            fn seal(&self, ended_after: u32) -> Vec<u8> {
                if ended_after == M - 1 {
                    generate_seal_marker(LABEL, M as i32 + 1, &self.fi_hash, &self.seal_files)
                } else {
                    generate_short_seal_marker(
                        LABEL,
                        ended_after as i32,
                        &self.fi_hash,
                        &self.seal_files[..=ended_after as usize],
                    )
                }
                .into_bytes()
            }

            /// `store` holding files 0 to `ended_after`, written through
            /// `execute`, and then `seal`.
            fn written(&self, mut store: MemStore, ended_after: u32, seal: &[u8]) -> MemStore {
                for f in &self.files[..=ended_after as usize] {
                    store
                        .execute(&mut Cursor::new(f.clone()), f.len() as u64, false)
                        .unwrap();
                }
                store
                    .execute(&mut Cursor::new(seal.to_vec()), seal.len() as u64, true)
                    .unwrap();
                store
            }

            /// The tape a 1.6.0 writer leaves when it ended after
            /// `ended_after`, with no warning hazard.
            fn tape(&self, ended_after: u32) -> MemStore {
                self.written(MemStore::new(SBS), ended_after, &self.seal(ended_after))
            }

            /// A store whose early warning comes one byte into file
            /// `position`, and whose refused blocks land anyway (the hazard
            /// item 114 exists for): that file holds one block twice.
            fn hazard_in(&self, position: u32) -> MemStore {
                let before: u64 = self.files[..position as usize]
                    .iter()
                    .map(|f| pad_to_blocks(f.len() as u64, SBS as u64))
                    .sum();
                MemStore::new(SBS)
                    .with_early_warning_after(before + 1)
                    .with_refused_blocks_written()
            }
        }

        /// `seal` without its `ended_after` line: Layout 2's rule S3 read
        /// such a seal as full; Layout 3 has no S3, and rule S2 makes it
        /// unparseable (`volume-format-v3.md` §5).
        fn without_ended_after(seal: &[u8]) -> Vec<u8> {
            let text = String::from_utf8(seal.to_vec()).unwrap();
            let kept: Vec<&str> = text
                .lines()
                .filter(|l| !l.starts_with("ended_after = "))
                .collect();
            let out = kept.join("\n");
            assert!(
                !out.contains("ended_after =") && out.contains("requires = [\"mlkem768x25519\"]\n")
            );
            out.into_bytes()
        }

        /// A store over `inner` that records every position read.
        struct Recording {
            inner: MemStore,
            reads: Vec<u32>,
        }

        impl Store for Recording {
            crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
            fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
                self.reads.push(position);
                self.inner.read_file(position, sink)
            }
        }

        fn short(tier: Tier) -> ConfirmPlan<'static> {
            ConfirmPlan::new(tier).with_ending(Some(K))
        }

        fn kinds(evidence: &Evidence) -> Vec<(u32, MismatchKind)> {
            evidence
                .mismatches
                .iter()
                .map(|m| (m.position, m.kind))
                .collect()
        }

        /// A short plan reads the seal at K+1, hashes files 0 to K at the
        /// integrity tier, reads nothing after K+1, and passes — in every
        /// read order. The positive control: a full plan over the same tape
        /// does read past K+1 (M, where there is nothing), so the recorder
        /// sees reads there when they happen.
        #[test]
        fn a_short_plan_reads_the_seal_at_k_plus_one_and_nothing_after_it() {
            let p = planned();
            for (plan, checked) in [
                (short(Tier::Integrity), 7),
                (short(Tier::Integrity).with_order(ReadOrder::SealLast), 7),
                (short(Tier::Navigable), 2),
            ] {
                let mut store = Recording {
                    inner: p.tape(K),
                    reads: Vec::new(),
                };
                let evidence = store.confirm_with(&p.layout, plan).unwrap();
                assert!(evidence.mismatches.is_empty(), "{plan:?}: {evidence:?}");
                // Seal + File 3, and at the integrity tier Files 0-2 and
                // the slices at 4 and 5.
                assert_eq!(evidence.files_checked, checked, "{plan:?}");
                assert!(
                    store.reads.contains(&(K + 1)),
                    "{plan:?}: {:?}",
                    store.reads
                );
                assert!(
                    store.reads.iter().all(|r| *r <= K + 1),
                    "{plan:?}: read past the short seal: {:?}",
                    store.reads
                );
            }

            let mut store = Recording {
                inner: p.tape(K),
                reads: Vec::new(),
            };
            let control = store
                .confirm_with(&p.layout, ConfirmPlan::new(Tier::Navigable))
                .unwrap();
            assert!(
                store.reads.contains(&M),
                "positive control: the recorder sees a read past K+1: {:?}",
                store.reads
            );
            assert_eq!(kinds(&control), [(M, MismatchKind::SealUnreadable)]);
        }

        /// A full plan with no readback walks as before: `files_checked`
        /// and the verdict of every full-plan test above are unchanged, and
        /// a 1.6.0 full seal (which states `ended_after = M-1`) passes both
        /// tiers.
        #[test]
        fn a_full_plan_passes_a_full_1_6_0_seal_at_both_tiers() {
            let p = planned();
            let mut store = p.tape(M - 1);
            let full = store.confirm(&p.layout, Tier::Integrity).unwrap();
            assert!(full.mismatches.is_empty(), "{full:?}");
            assert_eq!(full.files_checked, M + 1);
            let quick = store.confirm(&p.layout, Tier::Navigable).unwrap();
            assert!(quick.mismatches.is_empty(), "{quick:?}");
            assert_eq!(quick.files_checked, 2);
        }

        /// Rule S2 (`volume-format-v3.md` §5): every seal states
        /// `ended_after`. A seal that states none (Layout 2's S3 read it as
        /// full) is unparseable under S6, so a full plan reads the tape as
        /// unsealed, never as sealed, and that is no evidence against the
        /// medium. The positive control: the same seal with its line passes.
        #[test]
        fn a_seal_stating_no_ended_after_is_no_seal_under_a_full_plan() {
            let p = planned();
            let mut whole = p.tape(M - 1);
            let evidence = whole.confirm(&p.layout, Tier::Navigable).unwrap();
            assert!(
                evidence.mismatches.is_empty(),
                "positive control: {evidence:?}"
            );

            let seal = without_ended_after(&p.seal(M - 1));
            let mut store = p.written(MemStore::new(SBS), M - 1, &seal);
            for tier in [Tier::Integrity, Tier::Navigable] {
                let evidence = store.confirm(&p.layout, tier).unwrap();
                assert_eq!(
                    kinds(&evidence),
                    [(M, MismatchKind::SealUnreadable)],
                    "{tier:?}"
                );
                assert!(
                    evidence.mismatches[0].actual.contains("rule S2"),
                    "{evidence:?}"
                );
                assert!(!evidence.proves_medium_bad());
            }
        }

        /// The hazard (ADR-0012 item 114): st reported a block refused that
        /// the drive kept, so entry K holds a block twice. The readback past
        /// the warning hashes entry K under the navigable tier too, and the
        /// mismatch proves the medium bad; so does the integrity tier. The
        /// positive control: a navigable confirm with no readback reads no
        /// content file and passes the same tape.
        #[test]
        fn the_readback_catches_a_refused_block_that_was_written_under_every_tier() {
            let p = planned();
            let store = p.hazard_in(K);
            let mut store = p.written(store, K, &p.seal(K));
            assert!(
                store.early_warning().is_some(),
                "the store saw the warning in file {K}"
            );
            assert!(
                store.files[K as usize].len() > 3 * SBS,
                "file {K} holds a refused block that landed, written again"
            );
            for tier in [Tier::Navigable, Tier::Integrity] {
                let plan = short(tier).reading_back(Some(K));
                let evidence = store.confirm_with(&p.layout, plan).unwrap();
                assert_eq!(
                    kinds(&evidence),
                    [(K, MismatchKind::ContentHashMismatch)],
                    "{tier:?}"
                );
                assert!(evidence.proves_medium_bad(), "{tier:?}");
            }
            let control = store
                .confirm_with(&p.layout, short(Tier::Navigable))
                .unwrap();
            assert!(
                control.mismatches.is_empty(),
                "positive control: without the readback the quick tier reads no content \
                 file: {control:?}"
            );
        }

        /// The warning in the last slice (K = M-1): the seal is full, and
        /// the readback still reads that slice back (item 114: "whether the
        /// tape then sealed short or … full").
        #[test]
        fn the_readback_after_a_warning_in_the_last_slice_reads_that_slice() {
            let p = planned();
            let store = p.hazard_in(M - 1);
            let mut store = p.written(store, M - 1, &p.seal(M - 1));
            let plan = ConfirmPlan::new(Tier::Navigable).reading_back(Some(M - 1));
            let evidence = store.confirm_with(&p.layout, plan).unwrap();
            assert_eq!(
                kinds(&evidence),
                [(M - 1, MismatchKind::ContentHashMismatch)]
            );
            let control = store.confirm(&p.layout, Tier::Navigable).unwrap();
            assert!(control.mismatches.is_empty(), "{control:?}");
        }

        /// A clean readback passes, and is the one content file the
        /// navigable tier reads. On tape it costs no motion beyond the
        /// quick confirm's own: the open's rewind, a space to File 3, a
        /// space on to K, then K and the seal after it with no space
        /// between them — one rewind and two forward spaces
        /// (`layout-session.md` counts three; the cursor needs only two).
        #[test]
        fn a_clean_readback_passes_and_costs_one_rewind_and_two_spaces_on_tape() {
            use crate::tape::fake::{FakeTape, Op};

            let p = planned();
            let mem = p.tape(K);
            let plan = short(Tier::Navigable).reading_back(Some(K));

            let mut recording = Recording {
                inner: p.tape(K),
                reads: Vec::new(),
            };
            let evidence = recording.confirm_with(&p.layout, plan).unwrap();
            assert!(evidence.mismatches.is_empty(), "{evidence:?}");
            assert_eq!(evidence.files_checked, 3, "File 3, entry K, the seal");
            assert_eq!(recording.reads, [3, K, K + 1]);

            for order in [ReadOrder::SealFirst, ReadOrder::SealLast] {
                let fake = FakeTape::with_files(mem.files.clone(), SBS);
                let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
                let evidence = store
                    .confirm_with(&p.layout, plan.with_order(order))
                    .unwrap();
                assert!(evidence.mismatches.is_empty(), "{order:?}: {evidence:?}");
                assert_eq!(
                    fake.ops(),
                    vec![
                        Op::Rewind,
                        Op::Space(3),
                        Op::Read(3),
                        Op::Space(K - 4),
                        Op::Read(K),
                        Op::Read(K + 1),
                    ],
                    "{order:?}"
                );
                assert_eq!(fake.rewinds(), 1);
                assert_eq!(fake.spaces(), 2);
            }
        }

        /// The full tier on a short tape, on tape: seal last (a write's
        /// `--full-confirm`), one rewind and one forward pass ending on the
        /// seal at K+1; seal first (`volume verify`), out to K+1, one rewind,
        /// and the pass to K. Neither moves past K+1.
        #[test]
        fn a_full_confirm_of_a_short_tape_on_tape_stops_at_the_short_seal() {
            use crate::tape::fake::{FakeTape, Op};

            let p = planned();
            let mem = p.tape(K);
            let plan = short(Tier::Integrity).reading_back(Some(K));
            let mut seal_last = vec![Op::Rewind];
            seal_last.extend((0..=K + 1).map(Op::Read));
            let mut seal_first = vec![Op::Rewind, Op::Space(K + 1), Op::Read(K + 1), Op::Rewind];
            seal_first.extend((0..=K).map(Op::Read));
            for (order, expected) in [
                (ReadOrder::SealLast, seal_last),
                (ReadOrder::SealFirst, seal_first),
            ] {
                let fake = FakeTape::with_files(mem.files.clone(), SBS);
                let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
                let evidence = store
                    .confirm_with(&p.layout, plan.with_order(order))
                    .unwrap();
                assert!(evidence.mismatches.is_empty(), "{order:?}: {evidence:?}");
                assert_eq!(fake.ops(), expected, "{order:?}");
            }
        }

        /// An interrupted full readback's checkpoints never stand in for
        /// the readback past the warning: entry K is read again, and the
        /// hazard is found. The positive control: without the readback, the
        /// same checkpoints skip K and the walk passes.
        #[test]
        fn a_checkpoint_never_stands_in_for_the_readback() {
            let p = planned();
            let store = p.hazard_in(K);
            let mut store = p.written(store, K, &p.seal(K));
            let checkpoints = Checkpoints {
                front_index_sha256: p.fi_hash.clone(),
                passed: p
                    .seal_files
                    .iter()
                    .filter(|f| f.position != 3 && f.position as u32 <= K)
                    .map(|f| (f.position as u32, f.sha256_encrypted.clone().unwrap()))
                    .collect(),
            };
            let resumed = short(Tier::Integrity).resuming(Some(&checkpoints));
            let evidence = store
                .confirm_with(&p.layout, resumed.reading_back(Some(K)))
                .unwrap();
            assert_eq!(kinds(&evidence), [(K, MismatchKind::ContentHashMismatch)]);
            let control = store.confirm_with(&p.layout, resumed).unwrap();
            assert!(
                control.mismatches.is_empty(),
                "positive control: the checkpoint skips K when nothing is owed: {control:?}"
            );
        }

        /// `ended_after_disagrees`, both directions, inconclusive: a seal at
        /// the position the plan reads that states another `ended_after` —
        /// a short seal stating K-1 at K+1, a full seal (M-1) at K+1, and a
        /// short seal stating K at M under a full plan.
        #[test]
        fn a_seal_stating_another_ended_after_disagrees_and_is_inconclusive() {
            let p = planned();
            let cases = [
                (Some(K), K, p.seal(K - 1), K + 1, K - 1),
                (Some(K), K, p.seal(M - 1), K + 1, M - 1),
                (None, M - 1, p.seal(K), M, K),
            ];
            for (ending, last, seal, at, states) in cases {
                let mut store = p.written(MemStore::new(SBS), last, &seal);
                for tier in [Tier::Integrity, Tier::Navigable] {
                    let plan = ConfirmPlan::new(tier).with_ending(ending);
                    let evidence = store.confirm_with(&p.layout, plan).unwrap();
                    assert_eq!(
                        kinds(&evidence),
                        [(at, MismatchKind::EndedAfterDisagrees)],
                        "{plan:?}"
                    );
                    let m = &evidence.mismatches[0];
                    let expected = ending.unwrap_or(M - 1);
                    assert_eq!(
                        m.expected,
                        format!("ended_after = {expected}, where the catalog says the tape ended")
                    );
                    assert_eq!(m.actual, format!("ended_after = {states}"));
                    assert!(!evidence.proves_medium_bad(), "{plan:?}");
                }
            }
        }

        /// A seal that disagrees keeps every finding but withholds the
        /// quarantine (coordinator's ruling on #420, §5: "inconclusive,
        /// never a quarantine"). A seal at K+1 stating K-1 says entry K is
        /// not part of the tape; the walk, reading under the catalog's K,
        /// hashed it anyway, and a wrong entry K is reported — but does not
        /// prove the medium bad. The control: the same wrong entry under a
        /// seal that agrees does.
        #[test]
        fn a_disagreeing_seal_keeps_what_the_plan_read_and_never_quarantines() {
            let p = planned();
            let mut store = p.written(MemStore::new(SBS), K, &p.seal(K - 1));
            store.files[K as usize][10] ^= 0xFF;
            let evidence = store
                .confirm_with(&p.layout, short(Tier::Integrity))
                .unwrap();
            assert_eq!(
                kinds(&evidence),
                [
                    (K + 1, MismatchKind::EndedAfterDisagrees),
                    (K, MismatchKind::ContentHashMismatch),
                ],
                "every finding is kept"
            );
            assert!(evidence.ending_disagrees());
            assert!(!evidence.proves_medium_bad());
            assert!(evidence.medium_evidence().is_empty());

            let mut agreeing = p.written(MemStore::new(SBS), K, &p.seal(K));
            agreeing.files[K as usize][10] ^= 0xFF;
            let control = agreeing
                .confirm_with(&p.layout, short(Tier::Integrity))
                .unwrap();
            assert_eq!(kinds(&control), [(K, MismatchKind::ContentHashMismatch)]);
            assert!(
                control.proves_medium_bad(),
                "positive control: the same wrong entry under an agreeing seal quarantines"
            );
        }

        /// The catalog and the tape ending in different places is, by the
        /// spec's reads, no seal where the catalog looks (§1.2 rule 6: a
        /// catalog reader reads the seal at `ended_after + 1` directly): a
        /// short plan over a tape that sealed full finds a data slice at
        /// K+1, and a full plan over a tape that sealed short finds nothing
        /// at M. Both are `seal_unreadable`, inconclusive.
        #[test]
        fn a_plan_and_a_tape_that_ended_elsewhere_find_no_seal_where_the_plan_looks() {
            let p = planned();
            let mut sealed_full = p.tape(M - 1);
            let evidence = sealed_full
                .confirm_with(&p.layout, short(Tier::Integrity))
                .unwrap();
            assert_eq!(kinds(&evidence), [(K + 1, MismatchKind::SealUnreadable)]);
            assert!(!evidence.proves_medium_bad());

            let mut sealed_short = p.tape(K);
            let evidence = sealed_short.confirm(&p.layout, Tier::Integrity).unwrap();
            assert_eq!(kinds(&evidence), [(M, MismatchKind::SealUnreadable)]);
            assert!(!evidence.proves_medium_bad());
        }

        /// The seal a resume's contact already read (#403) stands for the
        /// file at K+1 on a short tape, where the walk reads it.
        #[test]
        fn the_seal_a_contact_already_read_is_the_one_at_k_plus_one() {
            let p = planned();
            let seal = p.seal(K);
            let mut store = p.tape(K);
            store.files[K as usize + 1] = vec![0xFF; SBS];
            let without = store
                .confirm_with(&p.layout, short(Tier::Navigable))
                .unwrap();
            assert_eq!(kinds(&without), [(K + 1, MismatchKind::SealUnreadable)]);
            let with = store
                .confirm_with(&p.layout, short(Tier::Navigable).with_seal(Some(&seal)))
                .unwrap();
            assert!(with.mismatches.is_empty(), "{with:?}");
        }

        /// An ending or a readback the Layout cannot have is the caller's
        /// bug, as a Layout with no seal marker is: an `Err`, never a
        /// finding about the tape.
        #[test]
        fn an_ending_the_layout_cannot_have_is_an_error() {
            let p = planned();
            let mut store = p.tape(K);
            for plan in [
                ConfirmPlan::new(Tier::Navigable).with_ending(Some(M)),
                ConfirmPlan::new(Tier::Navigable).with_ending(Some(u32::MAX)),
                ConfirmPlan::new(Tier::Navigable).with_ending(Some(3)),
                short(Tier::Navigable).reading_back(Some(K + 1)),
                short(Tier::Navigable).reading_back(Some(3)),
            ] {
                assert!(store.confirm_with(&p.layout, plan).is_err(), "{plan:?}");
            }
            // M-1 is a full seal's ending, stated: the same walk as `None`.
            let stated = ConfirmPlan::new(Tier::Navigable).with_ending(Some(M - 1));
            let mut full = p.tape(M - 1);
            assert!(full
                .confirm_with(&p.layout, stated)
                .unwrap()
                .mismatches
                .is_empty());
        }
    }

    // --- #388: Logical Block Protection through the seam ---------------------

    /// A store reports what its open decided, and the drive's position:
    /// `TapeStore` from its device (here the in-memory tape), `MemStore`
    /// from what a test set. Neither moves the tape to answer.
    #[test]
    fn the_seam_carries_protection_and_the_drives_position() {
        let fake =
            crate::tape::fake::FakeTape::with_files(vec![vec![1; 8192], vec![2; 4096]], 4096);
        fake.state().protection = Protection::Lbp { reads: true };
        let mut tape = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        assert_eq!(tape.protection(), Protection::Lbp { reads: true });
        assert_eq!(tape.logical_position().unwrap(), Some(0), "at BOT");
        tape.read_file(1, &mut io::sink()).unwrap();
        // File 0 (2 blocks + filemark) and file 1 (1 block + filemark).
        assert_eq!(tape.logical_position().unwrap(), Some(5));
        let before = tape.motions();
        assert!(tape.arm_read_check().unwrap());
        assert!(fake.state().read_check_armed);
        assert_eq!(tape.motions(), before, "nothing counted, nothing moved");

        let unarmed = crate::tape::fake::FakeTape::with_files(Vec::new(), 4096);
        let mut tape = TapeStore::from_ops(unarmed.boxed(), u64::MAX).unwrap();
        assert_eq!(tape.protection(), Protection::NotApplicable);
        assert!(!tape.arm_read_check().unwrap());

        let mem = MemStore::new(4096);
        assert_eq!(mem.protection(), Protection::NotApplicable, "the default");
        let mut mem = MemStore::new(4096).with_protection(Protection::Unavailable("why".into()));
        assert_eq!(mem.protection(), Protection::Unavailable("why".into()));
        assert!(!mem.arm_read_check().unwrap() && mem.read_check_armed);
    }

    /// Item 174's double: a refusal of block 2 of file 1, surfacing in the
    /// write of file 3 (write-behind). The files from the refused one on are
    /// gone, the write is an `LbpRefusal`, and the position is the refused
    /// block until the next reposition — on both doubles.
    #[test]
    fn a_refusal_set_on_a_double_comes_back_as_the_drive_gives_it() {
        let bs = 4096usize;
        let three_blocks = vec![5u8; 3 * bs];
        let at = LbpRefusalAt::deferred(1, 2, 3);

        let mut mem = MemStore::new(bs).with_lbp_refusal(at);
        for _ in 0..3 {
            mem.execute(&mut &three_blocks[..], three_blocks.len() as u64, false)
                .unwrap();
        }
        let err = mem
            .execute(&mut &three_blocks[..], three_blocks.len() as u64, false)
            .unwrap_err();
        assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
        assert_eq!(mem.files.len(), 1, "file 1 on is gone");
        assert_eq!(mem.logical_position().unwrap(), Some(4 + 2));
        mem.reposition_for_resume(1).unwrap();
        assert_eq!(
            mem.logical_position().unwrap(),
            Some(4),
            "the start of file 1"
        );
        mem.execute(&mut &three_blocks[..], three_blocks.len() as u64, false)
            .unwrap();
        assert_eq!(mem.files.len(), 2, "set once, answered once");

        let fake = crate::tape::fake::FakeTape::with_files(Vec::new(), bs);
        fake.state().lbp_refusals.push(LbpRefusalAt {
            stored_before_refusing: true,
            ..at
        });
        let mut tape = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        for _ in 0..3 {
            tape.execute(&mut &three_blocks[..], three_blocks.len() as u64, false)
                .unwrap();
        }
        let err = tape
            .execute(&mut &three_blocks[..], three_blocks.len() as u64, false)
            .unwrap_err();
        assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
        assert_eq!(
            tape.logical_position().unwrap(),
            Some(4 + 3),
            "mhvtl: one past it"
        );
        assert_eq!(
            fake.state().files.iter().map(Vec::len).collect::<Vec<_>>(),
            [3 * bs, 3 * bs],
            "file 0 whole; file 1 up to and with the stored block"
        );
        tape.reposition_for_resume(1).unwrap();
        assert_eq!(tape.logical_position().unwrap(), Some(4));
    }
}
