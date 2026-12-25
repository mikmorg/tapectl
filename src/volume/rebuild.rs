//! `catalog rebuild --from-volume` (#136): reconstruct catalog rows from a
//! sealed tape when the database is gone and there is no backup.
//!
//! Before this, `volume import` registered a bare `volumes` row and nothing
//! else — enough to know a cartridge exists, not enough to restore from it.
//! `restore unit` resolves slices through `write_positions -> writes ->
//! stage_slices -> stage_sets -> snapshots -> volumes`, so a catalog missing
//! those rows cannot serve a restore however intact the tape is.
//!
//! # Where each fact comes from
//!
//! | Fact | Source | Why not elsewhere |
//! |---|---|---|
//! | label, uuid, media, capacity | ID thunk (File 0) | the tape's own claim |
//! | envelope positions | front index (File 3) | the plaintext map |
//! | unit name/uuid, version, slice map, each slice's sizes and hashes | envelope `MANIFEST.toml`, the slice authority | the front index may carry none of it (sacred invariant); the on-tape `catalog.db`'s `stage_slices` carries the same facts for a `sqlite3` reader, and a rebuild does not read them (review 15 SC2-2) |
//! | tenant name per unit | the operator envelope's `catalog.db` (`tenants`), else each tenant envelope's manifest | the operator manifest files every unit under the placeholder tenant `"operator"` |
//! | per-file index, `source_path`, sizes | operator envelope's `catalog.db` (#83), via `db::ontape_catalog` | no manifest carries files |
//! | each staging's file table and id map | operator envelope's `catalog.db` (`stage_files`, `stage_ids`; `volume-format-v3.md` §1.4), and nowhere else | a tenant envelope's text is for the heir and for a restore given a tenant's key; a second source would give two answers (T4.9, ADR-0012 items 265, 276) |
//! | a staging's stream length, compression and writer's tar | the same `catalog.db`'s `stage_sets` (item 295), the manifest block as the fallback | a copy's file table and MANIFEST state them |
//! | when a version was taken, what it left out, when and by which tapectl its staging was made | the same `catalog.db` (2.5.0), the manifest block as the fallback for the first and the last | a tape that states none leaves them NULL, "not recorded", never the day of the rebuild |
//!
//! The `catalog.db` is read in the one shape this tapectl writes; a file of
//! any other shape (those written before 1.1.0 among them) is refused,
//! naming what was found (`db::ontape_catalog::check_shape`,
//! `volume-format-v3.md` §1.4; ADR-0012 item 258(d)).
//!
//! # What it deliberately does not do
//!
//! **It does not verify the tape.** `volume verify` exists and does it
//! properly; bundling a second, weaker verification into a rebuild would
//! produce a command whose success means something different from either.
//! The slice hashes recorded here are the ones the tape claims for itself —
//! run `volume verify` afterwards to make them a checked claim.
//!
//! **It asserts `sealed` only for a tape it read the seal of** (ADR-0012,
//! #458). It does verify that one thing, cheaply: the seal marker at File 0's
//! `[layout] seal_marker` must read, parse, be one this tapectl may read,
//! name this volume and bind the front index beside it
//! ([`format::judge_seal`], the judgement `volume resume`'s adoption of a
//! lost write shares). Without it the tape is an unsealed one — an
//! interrupted or aborted write, whose slices follow the envelopes and may
//! never have been laid down — and the rows it inserts are the catalog's own
//! shape for that: the volume `initialized`, its writes `aborted`, its
//! positions `pending`. Present, so the data is findable, and ineligible, so
//! nothing counts it as a copy. A seal this tapectl must not interpret (an
//! unknown `requires`) refuses the rebuild instead.
//!
//! **A tape that ended early is read by its seal** (#420; `volume-format-v3.md`
//! §1.2 rule 6, §5.2). The seal is located as the last file when the medium
//! ends before File 0's pointer (the tape map's
//! [`locate_and_judge_seal`](crate::volume::tape_map::locate_and_judge_seal)).
//! Its `ended_after` K is recorded on an inserted volume row, and every block
//! is split by its positions and the seal (§5.3, ADR-0012 item 288): a
//! staging with every slice at or before K is `completed`, one with some of
//! them is a `range`, one with none gets no `writes` row (it was planned and
//! not written, and its slices stay staged), positions after K are
//! `pending`, and nothing after K is read. A full seal rebuilds as before.
//!
//! **It inserts only what is missing, and never edits what it finds.** Run it
//! over ten cartridges twice and it adds nothing the second time. This is
//! what makes a rebuild safe to run against a catalog that is damaged rather
//! than absent: it can only ever add. The order matters in one way: a unit's
//! name and owner are the first tape's. Tapes written before and after a
//! `unit rename` or a `tenant reassign` disagree; a later tape that does is
//! reported ([`RebuildReport::units_disagreeing`], review 15 Q12, ADR-0012
//! item 365) and the rebuild exits 1, and the operator settles it by hand.
//!
//! **A unit is its uuid** (ADR-0012 item 249, #527). A tape's unit is found
//! in the catalog by its uuid, under whatever name the catalog now gives it
//! (`unit rename` changes the name, never the uuid). A tape's unit whose
//! NAME the catalog already gives a unit of ANOTHER uuid is a different unit
//! (one renamed away and a new one given its old name, or a catalog and a
//! tape of different generations), and it is refused, by name: nothing of
//! it is recorded and no copy is counted for it
//! ([`RebuildReport::refused_units`]); the rest of the tape rebuilds. The
//! one exception to "any order": when two tapes carry two units of one name
//! into a catalog that has neither, the tape rebuilt first gives the name its
//! unit, and the other tape's is the one refused. Renaming the catalog's
//! unit (`unit rename`) and rebuilding the other tape again records it.
//!
//! **It records provenance as an `events` row, not a column.** A rebuilt row
//! is not a different kind of row — ADR-0001 has the catalog as a ledger of
//! claims, and "tapectl claims this because the tape said so" is exactly the
//! sort of claim the events log exists to hold.
//!
//! # Escrow coverage
//!
//! For tapes written after 2026-09-11 the recorded recipient list rides in
//! `catalog.db` and is copied into `stage_sets.key_fingerprints`, so coverage
//! is recorded, not guessed. For older tapes it is NULL: `origin = 'rebuilt'`
//! (migration 010) lets `policy::escrow` report that as **unknown** — still
//! not covered, every gate still refuses — with the attest path named
//! (#137). Attestation is `catalog rebuild --key <escrow>`.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::crypto::identity::AnyIdentity;
use crate::db::files as files_db;
use crate::db::ontape_catalog;
use crate::db::stage_files as stage_files_db;
use crate::db::stage_ids as stage_ids_db;
use crate::error::{Result, TapectlError};
use crate::store::Store;
use crate::volume::envelope::{self, EnvelopeManifest, OpenError, OpenedEnvelope};
use crate::volume::format;
use crate::volume::tape_map;

/// What a rebuild inserted. Every counter is rows actually written — a second
/// run over the same cartridge reports zeroes, which is the idempotence
/// claim made observable rather than asserted.
#[derive(Debug, Clone, Default)]
pub struct RebuildReport {
    pub label: String,
    pub uuid: String,
    pub envelopes_opened: usize,
    pub tenants: usize,
    pub units: usize,
    pub snapshots: usize,
    pub stage_sets: usize,
    pub slices: usize,
    pub writes: usize,
    pub positions: usize,
    pub files: usize,
    pub volume_inserted: bool,
    /// Whether the operator envelope carried `catalog.db`. True on every
    /// report: a tape without one is refused (ADR-0012 item 258(d)). Kept
    /// because `catalog rebuild --json` states it.
    pub had_catalog_db: bool,
    /// Whether ownership came from `catalog.db`'s `tenants` table rather than
    /// from decrypting every tenant envelope. True on every report: the one
    /// shape of `catalog.db` this tapectl reads carries it. Kept because
    /// `catalog rebuild --json` states it.
    pub tenants_from_catalog_db: bool,
    /// Stage sets whose escrow receipt (`key_fingerprints`) rode the tape in
    /// `catalog.db`. For those, #137 does not arise: coverage is recorded,
    /// not unknown.
    pub receipts_from_tape: usize,
    /// Stage sets whose coverage was DEMONSTRATED this run: the supplied key
    /// is the registered escrow key and it decrypted a slice header. Proof,
    /// not a receipt (CTO grilling Q2/Q10).
    pub attested: usize,
    /// True when the supplied key's public half is the escrow recipient this
    /// catalog has registered. Attestation happens only then — an operator
    /// key opening a slice proves operator coverage, which is not the claim.
    pub key_is_escrow: bool,
    /// Rebuilt stage sets on this volume still without a receipt after this
    /// run — the ones that read `escrow: ?` until attested.
    pub unknown_remaining: i64,
    /// Issue #236 finding 1: `attest_escrow` leaves a stage set unattested
    /// on three distinct arms, and printing the SAME sentence for all three
    /// collapses `Unknown` into `Gap` at exactly the moment #137 invented
    /// the distinction for. This counts the one arm that IS actually a Gap
    /// statement: the escrow key was read successfully and demonstrably is
    /// not a recipient of the slice (`age::DecryptError::NoMatchingKeys`) --
    /// permanent, no re-run changes it.
    pub escrow_attest_not_recipient: usize,
    /// A stage set left unattested because its slice header could not be
    /// READ at all (`Store::read_file_head` errored -- a damaged patch of
    /// tape, an I/O error). This is `Unknown`, not `Gap`: the bytes may be
    /// perfectly escrow-covered and merely unreadable at this position, a
    /// different problem with a different remedy (`volume verify`, another
    /// copy, a different block size).
    pub escrow_attest_unreadable: usize,
    /// A stage set left unattested because the bytes were read but did not
    /// parse as an age header (any `age::DecryptError` other than
    /// `NoMatchingKeys`). Also `Unknown`, not `Gap` -- a parse failure says
    /// nothing about whether the escrow key is a recipient.
    pub escrow_attest_unparseable: usize,
    /// Units whose tenant could not be read from any tenant envelope on this
    /// cartridge, and were therefore filed under `--tenant`'s fallback.
    pub units_without_tenant_envelope: Vec<String>,
    /// The tape's units this run refused (ADR-0012 item 249, #527): each
    /// carries a name the catalog gives a unit of another uuid, so it is
    /// another unit. Nothing of it was recorded (no unit, snapshot, stage
    /// set, write, position or file row) and no copy is counted for it;
    /// the rest of the tape rebuilt. Listed on every run, a re-run that
    /// changes nothing included, until the name is free.
    pub refused_units: Vec<RefusedUnit>,
    /// The tape's units the catalog already holds (by uuid) under another
    /// name or owner than this tape gives (review 15 Q12, SC2-1, ADR-0012
    /// item 365): tapes written before and after a `unit rename` or a
    /// `tenant reassign` disagree, and a rebuild keeps what it finds (#158),
    /// so the catalog holds the first tape's. Reported, never edited; the
    /// operator settles each by hand. Listed on every run, a re-run that
    /// changes nothing included.
    pub units_disagreeing: Vec<DisagreeingUnit>,
    /// Tenant envelopes no copy of which could be read (issue #451), one
    /// description each (kind, position, the backup's position, why). The
    /// rebuild went on without them only because the operator envelope's
    /// `catalog.db` names every unit's owner (generation 2 or 3): nothing
    /// else a tenant envelope holds is needed to rebuild the catalog. Empty
    /// when every envelope read. An unreadable OPERATOR envelope, or any
    /// unreadable envelope on a tape whose `catalog.db` cannot name owners,
    /// refuses the rebuild instead.
    pub unreadable_tenant_envelopes: Vec<String>,
    /// Set (to the status found) when this label already had a `volumes` row
    /// and that row's status was not `sealed` — an imported `active` row, for
    /// instance. `None` when the row was freshly inserted here (`sealed` for a
    /// sealed tape, see `insert_all`; for an unsealed one see
    /// [`Self::unsealed_reason`], which is the report of that, not this) or was
    /// already `sealed`.
    ///
    /// This is report-only (issue #158): the rebuild proved the tape
    /// readable and complete, but it never edits a row it merely finds — see
    /// this module's "What it deliberately does not do". Overwriting a
    /// status an operator established on purpose would destroy a fact,
    /// not a mistake, so the fix is to surface the mismatch, not repair it.
    ///
    /// Since ADR-0012's 2026-09-17 amendment (issue #242) this field no
    /// longer catches a verify-quarantined row: that row's status now stays
    /// `sealed` (only `observed_condition` moves), so it passes THIS check.
    /// [`RebuildReport::volume_condition_mismatch`] is the sibling that
    /// catches it — additive, not a replacement, because a write-path
    /// quarantine (never sealed) can still leave a non-`sealed` status here
    /// too, and both facts can in principle be true of the same row at once.
    pub volume_status_mismatch: Option<String>,
    /// Set (to the condition found) when this label already had a `volumes`
    /// row and that row's `observed_condition` was not `ok` — most often a
    /// `quarantined` one a failed `volume verify` produced on purpose,
    /// before the database that recorded why was lost. `None` when the row
    /// was freshly inserted here (always `ok`, see `insert_all`) or was
    /// already `ok`.
    ///
    /// Same report-only discipline as [`RebuildReport::volume_status_mismatch`]
    /// (issue #158): a condition an operator's own verify established is a
    /// fact, not a mistake, so this surfaces it rather than repairing it.
    pub volume_condition_mismatch: Option<String>,

    // --- the tape's own dates (issue #305) ----------------------------------
    //
    // What the medium says about when it was written, in the catalog's
    // `YYYY-MM-DD HH:MM:SS` form — reported whether or not a row was
    // inserted, so an operator rebuilding onto a row they already had can
    // still read them. `None` is "the tape does not say" (a File 0 without
    // the key, or no valid seal marker), never a stand-in date.
    /// File 0's `created_at`: when `volume write` planned the write that made
    /// this tape (before the tape moved; a resumed write keeps the first
    /// attempt's). Written to an INSERTED row's `created_at` and
    /// `first_write`.
    pub written_at: Option<String>,
    /// The seal marker's `sealed_at`. Written to an INSERTED row's
    /// `sealed_at` and `last_write`.
    pub sealed_at: Option<String>,
    /// File 0's `load_count_at_write`: the chip's load count when the write
    /// was planned. Reported only — `cartridges.total_load_count` is the
    /// chip's live figure and a years-old one must not overwrite it.
    pub load_count_at_write: Option<i64>,
    /// Set (to the catalog's own value) when this label already had a row
    /// whose `sealed_at` disagrees with the seal marker's by more than
    /// [`SEALED_AT_TOLERANCE_SECS`]. Report-only, like
    /// [`Self::volume_status_mismatch`] (issue #158): the row keeps its own.
    /// A row with no `sealed_at` (sealed before migration 018) is not a
    /// disagreement — it recorded nothing to disagree with.
    pub volume_sealed_at_mismatch: Option<String>,

    // --- the seal (issue #458) ----------------------------------------------
    //
    // ADR-0012: the rebuild "asserts `sealed` only after reading the seal
    // marker; otherwise the row is present-but-unverified and ineligible".
    /// `None` when the seal marker at File 0's `[layout] seal_marker` read,
    /// parsed, is one this tapectl may read, names this volume and binds the
    /// front index beside it: the tape is sealed, and a row this run inserts
    /// is `sealed` with `completed` writes. `Some(why)` when it did not: the
    /// tape is an unsealed one (an interrupted or aborted write). A row this
    /// run inserts is then `initialized` with `aborted` writes and `pending`
    /// positions — what the catalog holds for a native aborted write, and
    /// not a copy — and `why` names the part that failed. A seal this
    /// tapectl must NOT interpret (an unknown `requires`) is not this: it
    /// refuses the rebuild, as every other reader of the tape does.
    pub unsealed_reason: Option<String>,
    /// With [`Self::unsealed_reason`]: the seal could not be READ (a read
    /// error, or a medium whose end is not known), so the tape is NOT known
    /// to lack one. A row this run inserts is then `initialized` with
    /// `aborted` writes as for any unsealed tape, and is also `quarantined`
    /// (`observed_condition`), with a `seal_unreadable` event, so that no
    /// command writes or resumes it as an unsealed tape (ADR-0012 #277, #582).
    /// A found row is never edited (#158).
    pub seal_read_failed: bool,
    /// With [`Self::unsealed_reason`] (DI-6, #613): a seal marker DOES parse
    /// where `volume-format-v3.md` §1.2 rule 6 found it, and the write path's
    /// contact check accepts it as a seal ([`LocatedSeal::refuses_a_write`]),
    /// so `volume write` refuses the tape whatever this rebuild judged of it
    /// (ADR-0003). The advice for the cartridge must not send the operator to
    /// write over it.
    pub seal_refuses_write: bool,
    /// DI-7 (#613): the seal was found where the front index (File 3) plans
    /// it, `.1`, after File 0's `[layout] seal_marker`, `.0`, found none
    /// there (§1.2 rule 6 names both as the planned position). File 0 and
    /// File 3 disagree, so File 0 is damaged. `None` when File 0's pointer
    /// found what was recorded.
    pub seal_found_by_front_index: Option<(i64, u32)>,
    /// A found `initialized` row that already held `aborted` writes when the
    /// seal read cleanly: what an earlier rebuild that could not read it left
    /// (#582). Report-only.
    pub found_writes_aborted: bool,
    /// This run FINISHED the record an earlier rebuild began (ADR-0012 item
    /// 302, #582): the found row was the one a rebuild that could not read the
    /// seal had recorded ([`SEAL_UNREADABLE_EVENT`]), nothing had changed it
    /// since, and this run read the seal cleanly, so the volume is now
    /// `sealed`, its quarantine cleared, its writes and positions a sealed
    /// tape's. Event [`SEAL_PROMOTED_EVENT`].
    pub seal_promoted: bool,
    /// The status of the `volumes` row this run FOUND, when it found one.
    /// `None` when the row was inserted here. Report-only: a found row is
    /// never edited (#158), so this is how an unsealed tape under a row the
    /// catalog holds as `sealed` is told apart from one under `initialized`.
    pub found_volume_status: Option<String>,

    // --- where the tape ended (#420, `volume-format-v3.md` §5.1) -------------
    //
    // A 1.6.0 tape may end early, at a short seal; the seal is found by §1.2
    // rule 6 and trusted over the plan.
    /// `Some(K)` when the tape sealed SHORT, its seal at K+1 stating
    /// `ended_after = K`: every planned position after K is not on it. `None`
    /// for a full seal, and for an unsealed tape. An inserted row records it
    /// as `volumes.ended_after`.
    pub ended_after: Option<u64>,
    /// Units, as `<unit> v<N>`, the tape's plan listed and its early end
    /// withdrew: every slice of theirs is planned after [`Self::ended_after`].
    /// They get no `writes` row (ADR-0012 item 288): never a copy here. A tape
    /// fact, listed whether or not this run inserted rows.
    pub unwritten_units: Vec<String>,
    /// The entries of [`Self::unwritten_units`] whose block gives some slice
    /// no position on this tape (#478): a set the tape holds none of whose
    /// other slices are planned on other tapes. Such a version restores from
    /// tapes whose ranges together hold every slice (ADR-0012 items 101 and
    /// 131).
    pub unwritten_spanning_units: Vec<String>,

    // --- spanning (#478, ADR-0012 items 121, 128 and 130) -------------------
    //
    // `volume-format-v3.md` §5.3: a block splits three ways, as confirm
    // splits the row (`layout-session.md`, "Confirm of a short ending"):
    // `completed` when the tape holds every slice of the set, `range` when it
    // holds some, and no row when it holds none.
    /// The spannable sets this tape holds as a range: some, not all, of the
    /// set's slices have a `tape_position` at or before `ended_after` (every
    /// planned position, on a full seal). Their writes are `range`: never a
    /// copy on their own (item 127). A tape fact, listed whether or not this
    /// run inserted rows. Empty for every tape with no spannable set.
    pub range_units: Vec<RebuiltRange>,
    /// `<unit> v<N>` of each version whose snapshot this run FOUND `staged`
    /// and made `current`, because with this tape every slice of a stage set
    /// of it is on a volume the catalog records sealed (item 128, the confirm
    /// rule; `layout-session.md` "Promotion and the retire floor"). Only for a
    /// spannable set: a snapshot row this run inserts is inserted with the
    /// status the rule gives it, and a whole unit's found snapshot is left
    /// as it was found, as before 1.7.0. Each also gets the snapshot's
    /// `sealed_current` status-change event, as confirm's promotion does
    /// (ADR-0012 item 144).
    pub versions_promoted: Vec<String>,
    /// `<unit> v<N>`, or `the staging of <unit> v<N>`, of each row this run
    /// FOUND, made by an earlier rebuild, and filled in from this tape: when
    /// the version was taken, what it left out, when and by which tapectl its
    /// staging was made (2.5.0). Empty for a row the run inserts, and for a
    /// tape that states nothing the catalog does not have.
    pub facts_filled: Vec<String>,
    /// The spannable versions on this tape that some slice of is still on
    /// no tape this catalog records, after this run: the to-do list's span
    /// half (item 130, `volume-format-v3.md` §1.5). Each names the missing
    /// slices and the volumes this tape's cross-volume index says hold them.
    /// Such a version stays `staged` and reads 0 copies until they are
    /// rebuilt (item 128).
    pub spans_in_progress: Vec<SpanInProgress>,

    /// Set when this label already had a row whose `ended_after` disagrees
    /// with the seal's (`"none"` when the row records a full seal or no seal
    /// and the tape is short, or the row's K otherwise). Report-only (#158):
    /// a row whose seal this catalog recorded keeps its own.
    pub volume_ended_after_mismatch: Option<String>,
    /// True when this run recorded the tape's `ended_after` on a row it FOUND
    /// with no seal recorded and no ending (`sealed_at` and `ended_after`
    /// NULL; the #360 lost write): not a status (#158 stands) but the fact
    /// `volume verify` needs to find that tape's seal, and the one
    /// layout-session.md has a rebuild record "from the seal it located".
    pub ended_after_recorded: bool,

    // --- cartridge identity (issue #165) -----------------------------------
    //
    // Before this, `insert_all` wrote a `volumes` row and its unit chain and
    // nothing else: no `cartridges` row, no `cartridge_volumes` mount, so a
    // recovered tape could never be re-bound (`cartridge mark-erased`,
    // `cartridge move`/`info` all die with no row to name). ADR-0012's
    // ruling: "`catalog rebuild --from-volume` binds the cartridge it
    // observed (from File 0's identity)". These fields are additive; every
    // key above is unchanged.
    /// The cartridge this volume was bound (or would be bound) to, once
    /// resolved — set even when nothing NEW was written this run (an
    /// idempotent second rebuild still names it), unlike the write counters
    /// below.
    pub cartridge_barcode: Option<String>,
    /// A new `cartridges` row was inserted this run, from File 0's identity
    /// alone (no catalog and no `--cartridge` — rebuild resolves its own
    /// identity claim, never `binding::lookup_cartridge`'s).
    pub cartridge_registered: bool,
    /// The cartridge registered this run would have taken File 0's volume
    /// label as its barcode (ADR-0012 item 226), but another cartridge
    /// already wears it: this one keeps its chip serial as the placeholder.
    /// The label, when so; `None` otherwise.
    pub cartridge_label_taken: Option<String>,
    /// A `cartridge_volumes` mount was opened this run. `false` on an
    /// idempotent re-run that found the volume already mounted to the same
    /// cartridge, and `false` when [`Self::unbound_reason`] is set — a
    /// tape whose identity File 0 cannot attest is inserted unbound, on
    /// purpose (do not force one).
    pub cartridge_bound: bool,
    /// The bound cartridge row had no `serial_number` recorded, and this
    /// contact separately observed one and recorded it (`NULL` → value,
    /// once — ADR-0012).
    ///
    /// Set from any of THREE sources. Two are the `operator`-identity ones
    /// (issue #221): `resolve_operator_identity`'s own learn branch, when the
    /// row is still found by BARCODE and only then discovered to lack a
    /// serial; or the pre-transaction `binding::corroborate_volume` contact
    /// check in `rebuild_from_store`, when this same tape's label already
    /// names a bound cartridge and this contact is the first to observe its
    /// serial — which happens BEFORE the transaction, so it can teach the row
    /// its serial and make `resolve_operator_identity` find it BY that serial
    /// instead, skipping its own learn branch entirely.
    ///
    /// The third is on the `mam`-identity path (issue #214):
    /// `resolve_mam_identity` finding the row by the operator's unconfirmed
    /// CLAIM (`operator_serial`) and promoting it. That path used to be
    /// unreachable — the note that once stood here, "the `mam`-identity path
    /// only ever finds a row BY its serial, so it always already has one",
    /// was exactly the asymmetry #214 closed.
    ///
    /// Either way the row changed, so this field must be true.
    pub serial_learned: bool,
    /// Whether THIS contact observed a medium serial at all (a real drive
    /// read returned `Some`, whether or not it matched anything) — distinct
    /// from [`Self::serial_learned`], which is whether that observation was
    /// recorded onto a row. `false` covers two different facts a report
    /// reader needs told apart: no backend was configured for this device at
    /// all (ADR-0010's DR leniency — `catalog rebuild` stays usable with keys
    /// and no `drive add`), or a backend was configured and its drive
    /// simply reported no serial. `catalog rebuild` on a `MemStore` (every
    /// test in this module) also reads `false` — there is no MAM to read.
    pub serial_checked: bool,
    /// Cartridge `barcode` the resolved identity SUPERSEDED: File 0's
    /// `operator`-sourced barcode named one cartridge, but the serial this
    /// contact observed matched a DIFFERENT row — ADR-0012: "the loaded tape
    /// *is* that other cartridge". `None` in every other case, including
    /// every `mam`-identity rebuild (there is no barcode to supersede).
    pub cartridge_barcode_superseded: Option<String>,
    /// Volumes displaced from the bound cartridge this run — the same
    /// ADR-0010 record-don't-refuse displacement `volume init` performs,
    /// reachable here only when a chip serial proves the medium (a `mam`
    /// identity match, or an `operator` identity the observed serial
    /// superseded); an unwitnessed displacement is refused before any write
    /// (ADR-0012, issue #155's rule, rebuild's own version of it).
    ///
    /// Carries the ADR-0004 impact evidence, not just the label (issue
    /// #235). This was `Vec<String>`, and the impacts `mount_and_record`
    /// computes BEFORE it flips the row were dropped in the same statement
    /// that received them — so a unit could reach ZERO copies during an
    /// irreversible step on the disaster-recovery path and nothing said so.
    pub displaced: Vec<DisplacedVolume>,
    /// The bound cartridge's status was (and remains) `retired_permanent`.
    /// Rebuild records the mount as a physical fact — the tape IS on that
    /// cartridge — but never calls anything resembling `refuse_retired`, and
    /// never flips the status back to `in_use`: no amount of contact makes a
    /// medium declared permanently unfit fit again (ADR-0011).
    pub cartridge_retired: bool,
    /// Why the volume was inserted with NO cartridge binding at all: File 0's
    /// `[media]` records an empty `cartridge_serial` (a write with nothing to
    /// attest), or a non-empty serial with no `cartridge_identity_source`
    /// (the writer omits it when the volume's binding recorded none —
    /// UNKNOWN, and never assumed to be `"mam"`; `volume-format-v3.md` §1.1).
    /// A File 0 with no `[media]` table is refused, never inserted.
    /// `None` whenever a cartridge WAS resolved (bound, registered, or
    /// refused outright).
    pub unbound_reason: Option<String>,
    /// Stage sets that got their file table back this run (ADR-0012 item
    /// 265, #557): the rows of the operator envelope's `catalog.db`
    /// (`stage_files`, with the `stage_ids` id map of item 276) put into the
    /// catalog, so a copy written after `volume read-slices` carries the
    /// table and the map in its envelopes again. A stage set the catalog
    /// already held a table for is not counted: a found row is never edited.
    pub tables_restored: usize,
    /// `<unit> v<N>` of each stage set of this volume that has no file table
    /// after this run: this tape's `catalog.db` carried none for it (a tape
    /// no tapectl 2.0.0 wrote). A write refuses it by name until it is
    /// staged again (item 265); a restore of the unit's whole stream is
    /// unaffected.
    pub sets_without_table: Vec<String>,

    // --- the cross-volume index (#418 R4, `volume-format-v3.md` §1.5) -------
    //
    // A to-do list, never a source of rows: ADR-0001 has a claim about a tape
    // need contact with that tape, and this tape's index is a claim about
    // other tapes. Nothing below creates or changes a catalog row.
    /// Whether the operator envelope carried the index's `index/units.tsv`.
    /// True on every report: a tape without it is refused (ADR-0012 item
    /// 258(d)). Kept because `catalog rebuild --json` states it.
    pub had_index: bool,
    /// Why the index could not be used, when it was there and unreadable. The
    /// rebuild itself is not affected: the index is an aid, and a damaged
    /// aid must not stop the recovery it exists to speed.
    pub index_problem: Option<String>,
    /// The volumes the index names (other than this tape) that the catalog
    /// has no row for, after this rebuild: each is a tape to bring in and
    /// rebuild from. Sorted by label.
    pub index_volumes_missing: Vec<IndexedVolume>,
    /// The versions on this tape this run did not record as the catalog's
    /// (r33): each is marked ([`crate::db::marks`]) and said on every
    /// run. A refused unit is in `refused_units` and marked too.
    pub version_conflicts: Vec<VersionConflict>,
    /// The marks this run answered: the tape's version is the catalog's now.
    pub version_conflicts_settled: Vec<String>,
}

/// A version a tape holds that the catalog does not hold as that tape's (r33,
/// the CTO's ruling of 2026-12-22): the catalog holds the unit's version of
/// that number with other content, or cannot tell, or refused the unit. One
/// per mark ([`crate::db::marks::Kind::VersionConflict`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionConflict {
    /// The volume's label.
    pub volume: String,
    /// The unit as the tape names it, and the uuid the tape gives it.
    pub unit: String,
    pub unit_uuid: String,
    pub version: i64,
    /// `differ`, `unknown` (cannot be told), `refused` (a refused unit), or
    /// `merged` (an earlier build attached it: the count stands).
    pub verdict: String,
    /// What was found, in words.
    pub details: String,
}

impl VersionConflict {
    /// What giving the volume up would lose, in one line: the retire family's
    /// impact line and consent fact, and `audit`'s finding.
    pub fn fact(&self) -> String {
        let (volume, unit, v) = (&self.volume, &self.unit, self.version);
        match self.verdict.as_str() {
            "merged" => format!(
                "volume \"{volume}\" is counted as a copy of unit \"{unit}\" v{v}, but its \
                 content differs from the catalog's v{v}: the other copies counted for v{v} \
                 may not hold it"
            ),
            "refused" => format!(
                "volume \"{volume}\" holds a unit \"{unit}\" v{v} (uuid {}) that the catalog \
                 refused as another unit of that name: nothing of it is recorded, and no other \
                 copy of that content is known",
                self.unit_uuid
            ),
            "unknown" => format!(
                "volume \"{volume}\" holds unit \"{unit}\" v{v}, which cannot be told from the \
                 catalog's v{v}: it is not counted as a copy, and no other copy of its content \
                 is known"
            ),
            _ => format!(
                "volume \"{volume}\" holds unit \"{unit}\" v{v} with other content than the \
                 catalog's v{v}: it is not counted as a copy, and no other copy of that content \
                 is known"
            ),
        }
    }

    /// The `--json` object of a conflict, the same in `catalog rebuild` and
    /// the commands that give the volume up.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "volume": self.volume,
            "unit": self.unit,
            "unit_uuid": self.unit_uuid,
            "version": self.version,
            "verdict": self.verdict,
            "reason": self.fact(),
            "details": self.details,
        })
    }

    /// How to read what the tape holds, and how the mark ends.
    pub fn way_on(&self) -> String {
        let volume = &self.volume;
        let read = format!(
            "to read it, run the tape's own RESTORE.sh with the tenant's key, or rebuild a \
             second home that holds only this tape (with TAPECTL_HOME set to a new directory: \
             `tapectl init --operator <name> --no-escrow`, `tapectl catalog rebuild \
             --from-volume --device <device> --key <key file>`, then `tapectl restore unit {} \
             --to <dir> --device <device> --key <key file>`)",
            self.unit
        );
        match self.verdict.as_str() {
            "merged" => format!(
                "{read}; the catalog's v{} was left as it is, and the count stands: this \
                 warning ends only when the volume is given up (`tapectl volume retire \
                 {volume}`, which says first what that would lose)",
                self.version
            ),
            "refused" => format!(
                "{read}; to record it, rename the catalog's unit (`tapectl unit rename {} <new \
                 name>`), and a `tapectl catalog rebuild` of this tape then records it; or \
                 `tapectl volume retire {volume}` gives it up",
                crate::unit::shell_word(&self.unit)
            ),
            _ => format!(
                "{read}; a later `tapectl catalog rebuild` of this tape that finds the same \
                 content records it, and `tapectl volume retire {volume}` gives it up"
            ),
        }
    }
}

/// A unit of the tape that `catalog rebuild` refused (ADR-0012 item 249,
/// #527): its name is the name of a catalog unit of another uuid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedUnit {
    /// The name both units carry.
    pub unit: String,
    /// The version of the tape's unit this block holds.
    pub version: i64,
    /// The uuid the tape's `[[units]]` block states.
    pub tape_uuid: String,
    /// The uuid of the catalog's unit of that name.
    pub catalog_uuid: String,
}

impl RefusedUnit {
    /// Why, in one sentence, and the way on.
    pub fn describe(&self) -> String {
        format!(
            "{} v{} (uuid {}) is not the catalog's unit \"{}\" (uuid {}): two units of one \
             name, so nothing of it was recorded and it counts as no copy; to rebuild it, \
             rename the catalog's unit (`tapectl unit rename {} <new name>`) and run this \
             rebuild again",
            self.unit, self.version, self.tape_uuid, self.unit, self.catalog_uuid, self.unit
        )
    }
}

/// A unit the catalog holds by the tape's uuid, whose catalog name or owner
/// is not the one this tape gives (review 15 Q12, SC2-1, ADR-0012 item 365).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisagreeingUnit {
    pub uuid: String,
    /// The version of the tape's first block of this unit.
    pub version: i64,
    pub catalog_name: String,
    pub tape_name: String,
    pub catalog_tenant: String,
    /// The owner this tape names; `None` when no envelope or `catalog.db`
    /// on it names one (then only the name is compared).
    pub tape_tenant: Option<String>,
}

impl DisagreeingUnit {
    /// What disagrees, both sides, and the way to settle it.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.catalog_name != self.tape_name {
            parts.push(format!(
                "this tape names it \"{}\", the catalog \"{}\"",
                self.tape_name, self.catalog_name
            ));
        }
        if let Some(t) = self
            .tape_tenant
            .as_ref()
            .filter(|t| **t != self.catalog_tenant)
        {
            parts.push(format!(
                "this tape gives it to tenant \"{t}\", the catalog to \"{}\"",
                self.catalog_tenant
            ));
        }
        format!(
            "unit \"{}\" (uuid {}, v{} on this tape): {}; the catalog kept its own (a rebuild \
             never edits what it finds). Whichever tape is newer holds the later ruling: settle \
             it by hand with `tapectl unit rename` or `tapectl tenant reassign`",
            self.catalog_name,
            self.uuid,
            self.version,
            parts.join(", and ")
        )
    }
}

/// A volume a tape's cross-volume index names that the catalog lacks, with
/// what the index says it holds: a line of a disaster-recovery to-do list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedVolume {
    pub label: String,
    pub uuid: String,
    /// The chip serial of its cartridge; empty when none was read.
    pub cartridge_serial: String,
    /// Its medium's generation, so the reader knows which drives read it.
    pub generation: String,
    /// `sealed` or `quarantined`, as the index marked it.
    pub state: String,
    /// When it sealed (RFC 3339 UTC), as the index says; empty when unknown.
    pub sealed_at: String,
    /// The units and versions it holds, by tenant and unit.
    pub units: Vec<IndexedUnit>,
}

/// One unit's versions on an [`IndexedVolume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedUnit {
    pub tenant: String,
    pub unit: String,
    pub versions: Vec<i64>,
}

/// A spannable set this tape holds as a range (#478, ADR-0012 item 121;
/// `volume-format-v3.md` §5.3): the run of its stage set's slices on the tape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuiltRange {
    pub unit: String,
    pub version: i64,
    /// The lowest slice number of the run (1-based).
    pub first_slice: i64,
    /// The highest slice number of the run.
    pub last_slice: i64,
    /// N: the stage set's slices, every one listed in the manifest block.
    pub num_slices: i64,
}

impl RebuiltRange {
    /// `<unit> v<N> (slices F-L of N)`, or `(slice F of N)` for a run of one.
    pub fn describe(&self) -> String {
        format!(
            "{} v{} ({} of {})",
            self.unit,
            self.version,
            describe_slices(&[(self.first_slice, self.last_slice)]),
            self.num_slices
        )
    }
}

/// A spannable version some slices of which are on no tape this catalog
/// records (#478, ADR-0012 item 130): a line of the disaster-recovery to-do
/// list, as [`IndexedVolume`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanInProgress {
    pub unit: String,
    pub version: i64,
    /// N: the stage set's slices.
    pub num_slices: i64,
    /// The slices no tape this catalog records holds, in slice order.
    pub missing: Vec<i64>,
    /// The volumes other than this tape that this tape's cross-volume index
    /// (`index/units.tsv`, §1.5) names as holding one of [`Self::missing`],
    /// with the range each holds. Empty when the tape's index is unreadable or
    /// names none (a tape never names a tape written after it,
    /// ADR-0001).
    pub holders: Vec<SpanHolder>,
}

impl SpanInProgress {
    /// The missing slices as runs: `slices 1-2`, `slices 1-2, 5`.
    pub fn describe_missing(&self) -> String {
        describe_slices(&slice_runs(&self.missing))
    }
}

/// A volume an index names as holding slices of a [`SpanInProgress`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanHolder {
    pub label: String,
    pub uuid: String,
    /// The chip serial of its cartridge; empty when none was read.
    pub cartridge_serial: String,
    /// `sealed` or `quarantined`, as the index marked it.
    pub state: String,
    /// The range it holds, as the index states it (`first_slice`,
    /// `last_slice`); `None` where the index does not say.
    pub first_slice: Option<i64>,
    pub last_slice: Option<i64>,
}

impl SpanHolder {
    /// `L6-0001 (slices 1-2)`, or the label alone when the range is unknown.
    pub fn describe(&self) -> String {
        match (self.first_slice, self.last_slice) {
            (Some(first), Some(last)) => {
                format!("{} ({})", self.label, describe_slices(&[(first, last)]))
            }
            _ => self.label.clone(),
        }
    }
}

/// Consecutive slice numbers as `(first, last)` runs, in order.
pub fn slice_runs(numbers: &[i64]) -> Vec<(i64, i64)> {
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for n in sorted {
        match runs.last_mut() {
            Some((_, last)) if *last + 1 == n => *last = n,
            _ => runs.push((n, n)),
        }
    }
    runs
}

/// `slice 3`, `slices 1-2`, `slices 1-2, 5`.
fn describe_slices(runs: &[(i64, i64)]) -> String {
    let one = runs.len() == 1 && runs[0].0 == runs[0].1;
    let parts: Vec<String> = runs
        .iter()
        .map(|&(first, last)| {
            if first == last {
                first.to_string()
            } else {
                format!("{first}-{last}")
            }
        })
        .collect();
    format!("slice{} {}", if one { "" } else { "s" }, parts.join(", "))
}

/// One unit with a completed write on a volume this rebuild displaced, and
/// how many ADR-0004-eligible copies it still has ELSEWHERE — the count
/// `destructive::retire_impacts` derives, taken BEFORE the displaced
/// volume flipped to `erased`. `other_copies == 0` means this displacement
/// took the unit to zero.
#[derive(Debug, Clone)]
pub struct DisplacedUnit {
    pub unit_name: String,
    pub unit_status: String,
    pub other_copies: i64,
}

/// One volume displaced from the bound cartridge by this rebuild, with the
/// evidence `binding::mount_and_record` computed for it.
///
/// A public mirror of `binding::Displaced` rather than that type itself:
/// `Displaced` and `RetireImpact` are `pub(crate)`, and [`RebuildReport`] is
/// a public type integration tests read, so carrying them directly would put
/// a crate-private type in a public interface.
#[derive(Debug, Clone)]
pub struct DisplacedVolume {
    pub label: String,
    /// Every unit with a completed write on the displaced volume, in
    /// `retire_impacts` order (by unit name). Empty when the displaced
    /// volume held no completed write — a displacement that costs nothing.
    pub units: Vec<DisplacedUnit>,
    /// The warning, already rendered — the SAME lines `volume init` prints,
    /// from `binding::render_displacement` (issue #235). Rendered once, in
    /// the library, so the CLI only has to choose a stream and an indent.
    pub warning: Vec<String>,
}

impl DisplacedVolume {
    /// The units this displacement left with no eligible copy anywhere —
    /// ADR-0004 Tier 1's "the one fact that matters at the irreversible
    /// moment".
    pub fn zero_copy_units(&self) -> Vec<&str> {
        self.units
            .iter()
            .filter(|u| u.other_copies == 0)
            .map(|u| u.unit_name.as_str())
            .collect()
    }
}

impl RebuildReport {
    /// True when the run changed nothing — the catalog already knew this
    /// cartridge whole.
    pub fn is_noop(&self) -> bool {
        !self.volume_inserted
            && !self.seal_promoted
            && self.tenants == 0
            && self.units == 0
            && self.snapshots == 0
            && self.stage_sets == 0
            && self.slices == 0
            && self.writes == 0
            && self.positions == 0
            && self.files == 0
            && self.attested == 0
            && self.tables_restored == 0
            && !self.cartridge_registered
            && !self.cartridge_bound
            && !self.serial_learned
            && !self.ended_after_recorded
            && self.versions_promoted.is_empty()
            && self.facts_filled.is_empty()
            && self.displaced.is_empty()
    }
}

/// Read a sealed volume and insert whatever catalog rows are missing.
///
/// `keys` are the `--key` files, read by the caller before the drive was
/// opened (ADR-0012 2026-10-19 item 107): one operator or the escrow secret
/// key opens the operator envelope, and several may be given (the escrow key
/// among them attests, as with one). A tenant key cannot open the operator
/// envelope (its recipients are operator + escrow only) and is refused with
/// a pointer at `RESTORE.sh`, which is the heir path and does not need a
/// catalog at all. The keys are used for this call only: nothing is copied
/// into the home or registered.
#[allow(clippy::too_many_arguments)]
pub fn rebuild_from_volume(
    conn: &Connection,
    block_size: usize,
    keys: &[crate::crypto::keys::KeyFile],
    expect_label: Option<&str>,
    fallback_tenant: &str,
    backend_name: Option<&str>,
    scratch: &Path,
    // The no-medium check its caller took before the scratch directory
    // (`cli::catalog`), carrying the configuration the pre-store MAM read
    // resolves the drive's SCSI generic node through, so the loaded
    // medium's serial can be read and corroborated (issue #193). Optional by
    // construction: no matching backend means no serial, which is an
    // absence, which proceeds — the DR machine, exactly.
    check: &crate::tape::contact_runner::ReadCheck<'_, '_>,
) -> Result<RebuildReport> {
    let identities = crate::crypto::keys::KeyFile::all_identities(keys);
    // The pre-store MAM read, then the store, on the check its caller took.
    // LENIENT (ADR-0010): rebuild is THE disaster-recovery read path, so a
    // machine with keys and no `drive add` yields `None` — an absence,
    // which corroborates against nothing and proceeds.
    let mut drive = check.open(block_size)?;
    let (store, site) = drive.parts();
    rebuild_from_store(
        conn,
        store,
        &identities,
        expect_label,
        fallback_tenant,
        backend_name,
        scratch,
        check.device(),
        // The REAL reading, not the `MamInfo::default()` the rebuild hands
        // `mount_and_record` further down: that default exists so a
        // `total_load_count` COALESCE is a no-op rather than asserting a
        // reading nobody took, and reusing it here would record the same
        // invention as an observation.
        site,
    )
    .map_err(|e| name_keys_given(e, keys))
}

/// The opening of the refusal [`tenant_key_refusal_message`] makes: the
/// words [`name_keys_given`] swaps for the files the operator gave.
const TENANT_KEY_REFUSAL_LEAD: &str = "this key cannot open the operator envelope, so it is \
     neither an operator key nor the escrow key.";

/// The wrong-key refusal, naming the `--key` files that were given (item
/// 107): the same refusal, its first sentence about the files rather than
/// "this key". Any other error passes through untouched.
fn name_keys_given(e: TapectlError, keys: &[crate::crypto::keys::KeyFile]) -> TapectlError {
    let message = e.to_string();
    if keys.is_empty() || !message.contains(TENANT_KEY_REFUSAL_LEAD) {
        return e;
    }
    let named = crate::crypto::keys::KeyFile::describe(keys);
    let lead = if keys.len() == 1 {
        format!(
            "{named} cannot open the operator envelope, so it is neither an operator key nor \
             the escrow key."
        )
    } else {
        format!(
            "none of the key files given ({named}) can open the operator envelope, so none is \
             an operator key or the escrow key."
        )
    };
    TapectlError::Other(message.replacen(TENANT_KEY_REFUSAL_LEAD, &lead, 1))
}

/// The whole of the rebuild, over any [`Store`].
///
/// The store is a parameter of the PRODUCTION function, not a shape the tests
/// re-create for themselves: `MemStore` and `TapeStore` share one chain-walk
/// implementation, so a test that drives this drives the real logic. A test
/// harness that instead re-implemented the walk would be a fixture simpler
/// than the artifact — it would pass while the shipped path was broken.
#[allow(clippy::too_many_arguments)]
pub fn rebuild_from_store(
    conn: &Connection,
    store: &mut dyn Store,
    identities: &[AnyIdentity],
    expect_label: Option<&str>,
    fallback_tenant: &str,
    // The configured LTO backend's name; `None` falls back to the backend
    // type, matching `volume_import`.
    backend_name: Option<&str>,
    scratch: &Path,
    device_label: &str,
    site: crate::tape::contact::ContactSite<'_>,
) -> Result<RebuildReport> {
    // `volume_id` is NULL: the rebuild's whole premise is that the catalog
    // does not yet have a row for this volume — creating one is the
    // command's OUTPUT, not an input the contact can reference.
    //
    // The post-command health reading (issue #320), on every outcome. It
    // names no volume, as the contact names none: the row a rebuild inserts
    // is its output. On the DR machine this rebuild exists for there is
    // usually no backend, and then there is no reading and nothing fails.
    site.run(
        conn,
        None,
        // Its phases (issue #650 D5) name no catalog volume: drained (D3).
        crate::tape::contact_runner::Timings::Drain,
        |guard| {
            let r = rebuild_contacted(
                conn,
                store,
                identities,
                expect_label,
                fallback_tenant,
                backend_name,
                scratch,
                device_label,
                site.medium_serial(),
            );
            // Issue #335: the contact opened before the rebuild registered the
            // cartridge its chip serial names (or learned that serial onto a
            // row), so it recorded "medium serial matches no registered
            // cartridge" -- true then, false once this rebuild commits. Attach
            // it, as `volume init` does after binding. Only the chip-observed
            // serial is used, never a File 0 claim.
            if r.is_ok() {
                if let Some(serial) = site.medium_serial() {
                    guard.record_cartridge_by_serial(serial);
                }
            }
            r
        },
        &mut crate::tape::contact_runner::Plain,
    )
}

/// A File 0 whose identity, pointers or `[volume]` table does not read:
/// the reason, then the ways on that do not need it (review 15 B4b-6).
fn file0_unreadable(e: TapectlError) -> TapectlError {
    TapectlError::Other(format!(
        "{e}. The rebuild reads this tape by its File 0 and stops here; the tape's other files \
         may still read: `tapectl restore raw-volume` dumps every file as it is, and RESTORE.sh \
         (tape file 2) with a tenant key or the escrow key restores what opens"
    ))
}

/// [`rebuild_from_store`] minus the contact bookkeeping.
#[allow(clippy::too_many_arguments)]
fn rebuild_contacted(
    conn: &Connection,
    store: &mut dyn Store,
    identities: &[AnyIdentity],
    expect_label: Option<&str>,
    fallback_tenant: &str,
    backend_name: Option<&str>,
    scratch: &Path,
    device_label: &str,
    medium_serial: Option<&str>,
) -> Result<RebuildReport> {
    // Bounded (issue #400): read no further than `SMALL_FILE_CAP`.
    let thunk = tape_map::read_file0(store)?;
    // Before anything else of it is interpreted (ADR-0012 item 15).
    let tape_map::File0 {
        text: thunk_text,
        identity,
        pointers,
    } = tape_map::File0::judge(tape_map::File0::text_of(&thunk)).map_err(file0_unreadable)?;
    // Review 15 B4b-6: a File 0 whose identity does not read stops the
    // rebuild, and the refusal names what still reads the tape.
    let ident = identity.map_err(file0_unreadable)?;
    let pointers = pointers.map_err(file0_unreadable)?;
    let meta = format::parse_id_thunk_volume_meta(&thunk_text).map_err(file0_unreadable)?;
    // Every File 0 this tapectl writes carries `[media]` (ADR-0010); one
    // without it, or with one that does not parse, is not a tape this
    // tapectl reads (ADR-0012 item 258(d)), and is refused before anything
    // is recorded.
    let media = format::parse_id_thunk_media(&thunk_text).map_err(|e| {
        TapectlError::Other(format!(
            "this tape's File 0 has no readable [media] table ({e}), which every tape this \
             tapectl writes carries (volume-format-v3.md §1.1): this tapectl does not read \
             it. RESTORE.sh (tape file 2) with a tenant key or the escrow key still restores \
             what opens"
        ))
    })?;
    let identity = classify_media(&media);

    // Item 4 (issue #165): a `mam`-sourced File 0 that disagrees with a
    // serial THIS CONTACT actually observed is refused before any write.
    // `corroborate_volume` below only fires when `claim_volume_id` already
    // exists — the DR case (no row for this label yet) is the NORMAL one for
    // a rebuild, and it returns `Agreed` unconditionally on an absent claim,
    // so it never sees this disagreement on a fresh rebuild.
    if let RebuildIdentity::Mam(s) = &identity {
        if let Some(observed) = medium_serial {
            if observed != s {
                return Err(TapectlError::Other(format!(
                    "wrong cartridge: this tape's File 0 records medium serial {s}, but the \
                     drive holds {observed}. Load the cartridge this tape's own identity \
                     names, or run without a configured backend for this device if you \
                     cannot. There is no --force for this — it is a fact tapectl cannot \
                     resolve on its own, not a risk to accept."
                )));
            }
        }
    }

    if let Some(expected) = expect_label {
        if expected != ident.label {
            return Err(TapectlError::Other(format!(
                "wrong tape: expected label \"{expected}\", found \"{}\" (uuid {})",
                ident.label, ident.uuid
            )));
        }
    }

    // Corroborate at contact (ADR-0012, issue #193), against the volume row
    // this tape says it is — when there IS one.
    //
    // This is the contact where the absence rule matters most: rebuild
    // exists for the catalog that does not know this tape, so `None` here is
    // the NORMAL case, not a failure. It corroborates only a cartridge
    // binding the catalog already holds, which is the one thing a rebuild
    // can contradict: a row saying this volume lives on cartridge A while
    // the drive reports B.
    let claim_volume_id: Option<i64> = crate::db::queries::volume_id(conn, &ident.label)?;
    // Issue #221: this can itself teach a bound cartridge row its serial
    // (`record_medium_serial`, committed straight to `conn` — there is no
    // `tx` yet) and print the "learnt" note to stderr. `report` does not
    // exist yet at this point (it is built below, once the operator
    // envelope is open), so the outcome is captured here and folded into
    // the struct literal instead of moving this call — corroboration must
    // stay the very first fact check, before any envelope is opened.
    let serial_learned_at_contact = match claim_volume_id {
        Some(volume_id) => {
            let medium = crate::volume::binding::MediumFacts::new(
                medium_serial.map(str::to_string),
                crate::volume::binding::file0_facts_from_text(&thunk_text),
            );
            matches!(
                crate::volume::binding::corroborate_volume(conn, volume_id, &ident.label, &medium)?,
                crate::volume::binding::Corroboration::SerialLearned { .. }
            )
        }
        None => false,
    };

    // At File 0's pointer; a negative one names no tape position and is
    // refused by name, as the adoption of a lost write refuses it.
    let fi_position = tape_map::front_index_by_file0(&pointers).map_err(TapectlError::Other)?;
    let fi = match tape_map::read_front_index(store, fi_position) {
        // Item 347 R3: refused by name, as an unreadable File 3 is.
        tape_map::FrontIndexRead::Inconsistent {
            index: tape_map::FrontIndex { position, .. },
            violations,
        } => {
            return Err(TapectlError::Other(format!(
                "{}. catalog rebuild reads the tape's envelopes by its front index and does not \
                 read an inconsistent one. `tapectl restore raw-volume` \
                 dumps the tape by the seal marker's own copy of the front index, and \
                 RESTORE.sh (tape file 2) restores by it",
                tape_map::not_consistent(position, &violations)
            )))
        }
        read => read.into_result()?,
    };
    let entries = &fi.doc.files;

    let EnvelopeWalk { opened, unreadable } =
        open_all_envelopes(store, entries, identities, scratch)?;
    // The operator envelope is the one a rebuild cannot do without, copy or
    // backup: it names every unit and carries the `catalog.db`.
    if let Some(op) = unreadable.iter().find(|u| u.is_operator()) {
        return Err(TapectlError::Other(op.message.clone()));
    }
    // Issue #458: whether the tape is SEALED, read before any row is written
    // and after the envelopes (the seal marker is the last file, so reading
    // it earlier would pass the head over the slices twice; `volume::
    // cost_budget` pins the motion). The same read dates the tape (#305).
    // #420: located by `volume-format-v3.md` §1.2 rule 6, so a tape that
    // ended early is read as sealed at its short seal, with `ended_after`.
    let front_index_plan = fi.seal_plan();
    let (
        LocatedSeal {
            verdict: seal,
            ended_after,
            read_failed: seal_read_failed,
            refuses_a_write: seal_refuses_write,
            ..
        },
        seal_found_by_front_index,
    ) = tape_map::judge_seal_by_both_plans(
        store,
        pointers.seal_marker,
        &fi,
        front_index_plan,
        &ident.label,
    );
    if let format::SealVerdict::Refused(why) = &seal {
        // Before the transaction, as every other reader of a tape refuses
        // one it must not interpret (`volume-format-v3.md` §1.2 rule 1).
        return Err(TapectlError::Other(why.clone()));
    }
    let dates = tape_dates(&thunk_text, entries, &seal, ended_after);
    let unsealed_reason = match &seal {
        format::SealVerdict::Unsealed(why) => Some(why.clone()),
        _ => None,
    };
    // Said only of a tape the rebuild records unsealed: a sealed tape
    // refuses a write by being one.
    let seal_refuses_write = seal_refuses_write && unsealed_reason.is_some();
    let operator = opened.iter().find(|e| e.is_operator()).ok_or_else(|| {
        TapectlError::Other(
            "no operator envelope could be opened on this tape — \
                 a rebuild needs the complete unit list it carries"
                .to_string(),
        )
    })?;
    // Every operator envelope this tapectl writes carries `catalog.db` (§1.4)
    // and the cross-volume index (§1.5). One that lacks either is not a tape
    // this tapectl reads (ADR-0012 item 258(d)): refused, naming what is
    // missing, before anything is recorded.
    let missing: Vec<&str> = [
        (
            operator.catalog_db.is_none(),
            "catalog.db (volume-format-v3.md §1.4)",
        ),
        (
            operator.index_units.is_none(),
            "cross-volume index (index/units.tsv, volume-format-v3.md §1.5)",
        ),
    ]
    .into_iter()
    .filter_map(|(absent, what)| absent.then_some(what))
    .collect();
    let Some(catalog_db) = operator
        .catalog_db
        .as_deref()
        .filter(|_| missing.is_empty())
    else {
        return Err(TapectlError::Other(format!(
            "this tape's operator envelope (tape file {}) carries no {}, which every tape this \
             tapectl writes carries: this tapectl does not read it. RESTORE.sh (tape file 2) \
             with a tenant key or the escrow key still restores what opens",
            operator.position,
            missing.join(" and no ")
        )));
    };

    let mut report = RebuildReport {
        label: ident.label.clone(),
        uuid: ident.uuid.clone(),
        envelopes_opened: opened.len(),
        had_catalog_db: true,
        serial_checked: medium_serial.is_some(),
        // Issue #221: a serial can be learnt at the pre-transaction
        // corroboration above, before `resolve_operator_identity` (which
        // sets this same field on its own learn branch) ever runs — once
        // the row is found BY that serial, `resolve_operator_identity`
        // takes its "already witnessed" branch instead, so its own
        // learn-branch write to this field never fires. Seeded here so a
        // rebuild that changed `cartridges.serial_number` before the
        // transaction even opened is not reported as `no_changes: true`.
        serial_learned: serial_learned_at_contact,
        written_at: dates.written_at.clone(),
        sealed_at: dates.sealed_at.clone(),
        load_count_at_write: dates.load_count_at_write,
        unsealed_reason,
        seal_read_failed,
        seal_refuses_write,
        seal_found_by_front_index,
        ended_after: ended_after.map(u64::from),
        ..Default::default()
    };

    let supplement = Supplement::load(catalog_db)?;
    // Issue #451: a tenant envelope that no copy of could be read is not
    // needed: the operator envelope's `catalog.db` names each unit's owner,
    // the operator manifest lists every unit and every slice, and the
    // receipts ride in `catalog.db`.
    if !unreadable.is_empty() {
        for u in &unreadable {
            tracing::warn!(
                position = u.position,
                type_label = %u.type_label,
                error = %u.message,
                "rebuild: a tenant envelope is unreadable in every copy; going on without it, \
                 the operator catalog.db names every unit's owner"
            );
        }
        report.unreadable_tenant_envelopes = unreadable.iter().map(|u| u.describe()).collect();
    }
    let tenant_of = tenant_index(&opened, &supplement);
    report.tenants_from_catalog_db = true;

    // `immediate_tx` (`db::busy` rule 2): the CLI holds a shared
    // `Connection`, so the transaction is unchecked (requiring `&mut` here
    // would ripple through every caller), and it takes the write lock at
    // BEGIN.
    //
    // Issue #413: no tape is read while this holds the write lock. The rows
    // the envelopes and `catalog.db` describe (all read above) and the
    // cartridge binding commit together; attestation, which reads one slice
    // header per unit off the tape, runs after the commit with each receipt
    // its own guarded UPDATE; the event is a second short transaction.
    let tx = crate::db::busy::immediate_tx(conn)?;
    let inserted = insert_all(
        &tx,
        &ident.label,
        &ident.uuid,
        &meta,
        &dates,
        &operator.manifest,
        &tenant_of,
        fallback_tenant,
        backend_name,
        &supplement,
        &mut report,
    )?;
    let volume_id = inserted.volume_id;
    resolve_and_bind_cartridge(
        &tx,
        volume_id,
        &ident.label,
        &identity,
        medium_serial,
        &meta,
        &media,
        &mut report,
    )?;
    // Review 15 Q4 (G2-3, ADR-0012 item 365): the provenance event is
    // written in the transaction that commits the rows, so a run killed
    // during the slice-header reads below (or a catalog busy at the second
    // transaction) never leaves rows with no `catalog_rebuild` event, the
    // anchor a lost write's adoption reads (#360). The second transaction
    // writes the event's full text once attestation and the to-do lists are
    // known. A run that recorded no row logs `catalog_rebuild_unchanged`
    // instead (B4b-5): it attached nothing, so it does not move the
    // adoption's verify anchor. The second transaction sets the action
    // again once attestation is known: a run that only attests changed the
    // catalog, and is a `catalog_rebuild` (r24-delta staging-audit-2).
    let event_id = record_event(&tx, &report, volume_id, device_label)?;
    tx.commit()?;

    // #478 (item 128): a snapshot this run found `staged` and made `current`
    // gets the status-change event confirm's promotion records, after the
    // commit and best-effort, for confirm's reason: an advisory row must not
    // roll back the rows it describes.
    for p in &inserted.promoted {
        if let Err(e) = crate::db::events::log_field_change(
            conn,
            "snapshot",
            p.snapshot_id,
            &p.unit_name,
            "sealed_current",
            "status",
            Some(&p.old_status),
            "current",
            Some(p.tenant_id),
        ) {
            tracing::warn!(
                snapshot_id = p.snapshot_id,
                unit = %p.unit_name,
                error = %e,
                "rebuilt, but the snapshot-promotion audit row could not be written"
            );
        }
    }

    // Issue #473's catalogues (1.x's archives) are not put back: no Layout 3 envelope
    // carries one (`volume-format-v3.md` §9). The file table and id map a
    // rebuild restores come from the operator envelope's `catalog.db`
    // (§1.4), which is T4.9's to port.

    // The cross-volume index (§1.5): after the rows above are committed, so
    // this tape itself is never listed as missing. Read-only on the catalog.
    let index = index_to_do(conn, operator, &ident.label, &ident.uuid, &mut report);
    // #478 (item 130): and the slices of a spanning version still on no tape
    // this catalog records, with the tapes the index names for them.
    span_to_do(
        conn,
        &inserted.sets,
        &index,
        &ident.label,
        &ident.uuid,
        &mut report,
    );

    // The rows above are committed, so the provenance event is recorded even
    // when attestation fails partway (a busy catalog, say); its error is
    // returned after. Re-running the rebuild attests what is left.
    let attested = attest_escrow(conn, store, identities, &operator.manifest, &mut report);

    let tx = crate::db::busy::immediate_tx(conn)?;
    // A set the tape did not take (#420, item 288) has no `writes` row and is
    // not counted: it is no copy on this tape, and its slice header may lie
    // past where the tape ended, so attestation from this tape is not the
    // remedy for it.
    report.unknown_remaining = tx.query_row(
        "SELECT COUNT(*) FROM stage_sets ss
         JOIN writes w ON w.stage_set_id = ss.id
         WHERE w.volume_id = ?1 AND ss.origin = 'rebuilt' AND ss.key_fingerprints IS NULL",
        params![volume_id],
        |r| r.get(0),
    )?;
    // The action too (r24-delta staging-audit-2): a run whose only change
    // is attesting receipts is a `catalog_rebuild`, as its report says.
    tx.execute(
        "UPDATE events SET details = ?1, action = ?3 WHERE id = ?2",
        params![
            event_detail(&report, device_label),
            event_id,
            rebuild_action(&report)
        ],
    )?;
    tx.commit()?;

    attested?;
    Ok(report)
}

/// Fill the report's cross-volume index fields from the operator envelope's
/// `index/units.tsv`: the volumes it names that the catalog has no row for.
///
/// **Reads the catalog, never writes it** (ADR-0001; §1.5): an index row is
/// one tape's claim about another, and a claim about a tape needs contact
/// with that tape, which only `catalog rebuild --from-volume` on that tape
/// has. A volume is known to the catalog by its uuid, or, for a catalog row
/// that never recorded one, by its label. An index that cannot be read is
/// reported and set aside: the rebuild it accompanies has already succeeded.
///
/// Returns the index's rows, for [`span_to_do`]: none for a tape without an
/// index, or with one that could not be used.
fn index_to_do(
    conn: &Connection,
    operator: &OpenedEnvelope,
    this_label: &str,
    this_uuid: &str,
    report: &mut RebuildReport,
) -> Vec<crate::volume::index::UnitsRow> {
    // Present on every tape this reads: one without is refused before it
    // gets here.
    let Some(path) = &operator.index_units else {
        return Vec::new();
    };
    report.had_index = true;
    let rows = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the extracted index/units.tsv: {e}"))
        .and_then(|text| crate::volume::index::parse_units(&text).map_err(|e| e.to_string()));
    let rows = match rows {
        Ok(rows) => rows,
        Err(why) => {
            tracing::warn!("rebuild: this tape's cross-volume index is unusable: {why}");
            report.index_problem = Some(why);
            return Vec::new();
        }
    };

    // The state this tape's own rows carry is `this-tape`: that is this
    // volume, rebuilt above. Anything else is another tape.
    let mut by_volume: std::collections::BTreeMap<(String, String), IndexedVolume> =
        std::collections::BTreeMap::new();
    for row in &rows {
        if is_this_tape(row, this_label, this_uuid) || row.volume.is_empty() {
            continue;
        }
        let volume = by_volume
            .entry((row.volume.clone(), row.volume_uuid.clone()))
            .or_insert_with(|| IndexedVolume {
                label: row.volume.clone(),
                uuid: row.volume_uuid.clone(),
                cartridge_serial: row.cartridge_serial.clone(),
                generation: row.generation.clone(),
                state: row.state.clone(),
                sealed_at: row.sealed_at.clone(),
                units: Vec::new(),
            });
        let unit = match volume
            .units
            .iter_mut()
            .position(|u| u.tenant == row.tenant && u.unit == row.unit)
        {
            Some(i) => &mut volume.units[i],
            None => {
                volume.units.push(IndexedUnit {
                    tenant: row.tenant.clone(),
                    unit: row.unit.clone(),
                    versions: Vec::new(),
                });
                volume.units.last_mut().expect("just pushed")
            }
        };
        if !unit.versions.contains(&row.version) {
            unit.versions.push(row.version);
        }
    }

    let known = |v: &IndexedVolume| -> Result<bool> {
        Ok(if v.uuid.is_empty() {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM volumes WHERE label = ?1)",
                params![v.label],
                |r| r.get(0),
            )?
        } else {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM volumes
                  WHERE uuid = ?1 OR (uuid IS NULL AND label = ?2))",
                params![v.uuid, v.label],
                |r| r.get(0),
            )?
        })
    };
    for (_, mut volume) in by_volume {
        match known(&volume) {
            Ok(true) => {}
            Ok(false) => {
                volume
                    .units
                    .sort_by(|a, b| (&a.tenant, &a.unit).cmp(&(&b.tenant, &b.unit)));
                for u in &mut volume.units {
                    u.versions.sort_unstable();
                }
                report.index_volumes_missing.push(volume);
            }
            Err(e) => {
                tracing::warn!(
                    "rebuild: cannot check the index's volumes against the catalog: {e}"
                );
                report.index_problem = Some(format!("cannot check the catalog: {e}"));
                report.index_volumes_missing.clear();
                return rows;
            }
        }
    }
    rows
}

/// Whether an index row is this tape's own: `this-tape`, or this label or
/// uuid.
fn is_this_tape(row: &crate::volume::index::UnitsRow, this_label: &str, this_uuid: &str) -> bool {
    row.state == "this-tape"
        || row.volume == this_label
        || (!row.volume_uuid.is_empty() && row.volume_uuid == this_uuid)
}

/// The to-do list's span half (#478, ADR-0012 item 130; `volume-format-v3.md`
/// §1.5 and §5.3): for each spannable set on this tape, the slices no tape
/// this catalog records holds after this rebuild, and the volumes this tape's
/// index (`index`, its rows) names as holding them. A version with such a
/// slice stays `staged` and reads 0 copies until they are rebuilt (item 128).
///
/// A slice is held when its copies ([`crate::policy::coverage::slice_copies`],
/// the one per-slice derivation) are not 0, or when this tape holds it: the
/// rebuild records this tape's seal without changing a found row's status
/// (#360's lost write is `initialized`), so it is counted here as the
/// promotion rule counts it. Reads the catalog, never writes it, and, as the
/// index half, never adds a row from an index (ADR-0001). A tape never names a
/// tape written after it, so the first tape of a span names no holder for its
/// tail: [`SpanInProgress::holders`] is then empty.
fn span_to_do(
    conn: &Connection,
    sets: &[RebuiltSet],
    index: &[crate::volume::index::UnitsRow],
    this_label: &str,
    this_uuid: &str,
    report: &mut RebuildReport,
) {
    for set in sets.iter().filter(|s| s.in_part) {
        let copies = match crate::policy::coverage::slice_copies(conn, set.stage_set_id) {
            Ok(copies) => copies,
            Err(e) => {
                tracing::warn!(
                    unit = %set.unit_name,
                    "rebuild: cannot read which slices of a spanning version are held: {e}"
                );
                continue;
            }
        };
        let missing: Vec<i64> = copies
            .iter()
            .filter(|c| c.copies == 0 && !set.held_here.contains(&c.slice_number))
            .map(|c| c.slice_number)
            .collect();
        if missing.is_empty() {
            continue;
        }
        let mut holders: Vec<SpanHolder> = Vec::new();
        for row in index {
            let same_unit = if row.unit_uuid.is_empty() {
                row.unit == set.unit_name
            } else {
                row.unit_uuid == set.unit_uuid
            };
            if !same_unit
                || row.version != set.version
                || row.volume.is_empty()
                || is_this_tape(row, this_label, this_uuid)
            {
                continue;
            }
            // A row that does not state its run may hold any of them.
            let holds_one = match (row.first_slice, row.last_slice) {
                (Some(first), Some(last)) => missing.iter().any(|n| (first..=last).contains(n)),
                _ => true,
            };
            if holds_one
                && !holders
                    .iter()
                    .any(|h| h.label == row.volume && h.uuid == row.volume_uuid)
            {
                holders.push(SpanHolder {
                    label: row.volume.clone(),
                    uuid: row.volume_uuid.clone(),
                    cartridge_serial: row.cartridge_serial.clone(),
                    state: row.state.clone(),
                    first_slice: row.first_slice,
                    last_slice: row.last_slice,
                });
            }
        }
        holders.sort_by(|a, b| (&a.label, &a.uuid).cmp(&(&b.label, &b.uuid)));
        report.spans_in_progress.push(SpanInProgress {
            unit: set.unit_name.clone(),
            version: set.version,
            num_slices: set.num_slices,
            missing,
            holders,
        });
    }
}

/// How much of a slice to read for attestation:
/// [`crate::crypto::MAX_AGE_HEADER_BYTES`], 64 KiB, the most any header
/// tapectl writes takes with its nonce (ADR-0012 item 336, step 2b). A
/// post-quantum header is 70 bytes of version and MAC lines, 1,557 bytes per
/// `mlkem768x25519` stanza and a grease stanza of up to 190; every write
/// refuses more than `crypto::recipient::MAX_RECIPIENTS` (41) recipients,
/// so `age::Decryptor::new_buffered` always finds the whole header in what
/// is read (buffered, step 4: age's plain `Decryptor::new` re-parses the
/// header for every read, about 2 s an open at 41 recipients).
/// Less than one tape block (512 KiB); `MemStore` pads to its block anyway.
const ATTEST_HEAD_BYTES: u64 = crate::crypto::MAX_AGE_HEADER_BYTES;

/// Attest escrow coverage by demonstration (#137, CTO grilling Q2/Q10).
///
/// A recorded recipient list is a claim tapectl wrote down. Stronger proof
/// exists when the escrow key is in hand: if it decrypts the slice, the slice
/// is escrow-covered. age puts the recipient stanzas in the header and
/// unwraps the file key before touching payload, so this reads one slice
/// *header* per stage set — `Store::read_file_head` — never the slice.
///
/// Applies only when the supplied key's public half is the escrow recipient
/// this catalog has REGISTERED. That is what makes "import the original
/// escrow key first" (the DR procedure's step one) load-bearing rather than
/// advisory: with a replacement identity registered, nothing attests. An
/// operator key is never used here — it opening a slice proves operator
/// coverage, which is not the claim being recorded.
///
/// It must be a SLICE, not the envelope: #115 showed the two can differ
/// (staged before the escrow key was registered, envelope written after).
///
/// Records `[<escrow public key>]` — only the key that was demonstrated; the
/// other recipients are unknown and are not invented. `origin` stays
/// `rebuilt`. Any failure other than "not a recipient" is logged and skipped:
/// attestation is an add-on, and a rebuild must not fail because of it.
fn attest_escrow(
    conn: &Connection,
    store: &mut dyn Store,
    identities: &[AnyIdentity],
    manifest: &EnvelopeManifest,
    report: &mut RebuildReport,
) -> Result<()> {
    let Some(registered) = crate::db::queries::escrow_public_key(conn)? else {
        return Ok(());
    };
    let Some(escrow_id) = identities.iter().find(|id| id.to_public() == registered) else {
        return Ok(());
    };
    report.key_is_escrow = true;
    // Issue #458: no slice header is read off a tape whose seal was not read.
    // Its slices may never have been laid down (the envelopes and the front
    // index precede them), so a head read would position past what the tape
    // holds, and coverage of a write that is not a copy is not in question.
    if report.unsealed_reason.is_some() {
        return Ok(());
    }
    let receipt = serde_json::to_string(&[registered.as_str()])
        .map_err(|e| TapectlError::Other(format!("receipt json: {e}")))?;

    // Each unit's first slice, in tape order, so the head reads move only
    // forward (issue #389: `TapeStore` spaces forward to a file ahead of the
    // head and rewinds for one behind it). The manifest lists units in the
    // order they were laid out, so this is normally that order already.
    //
    // #420 (`volume-format-v3.md` §5.1 R3): on a tape that ended early no
    // position after `ended_after` is read. A unit whose first slice lies
    // past it is not on this tape at all, and stays unknown here.
    //
    // #478 (ADR-0012 items 125 and 130, `volume-format-v3.md` §5.3 R6): a
    // slice with no `tape_position` (a range's slice planned on another
    // tape) is not on this tape either, so the slice read is the lowest-
    // numbered one THIS tape holds: slice 1 for a whole unit and for a range
    // that starts at it, the first of the run for a range that starts later.
    // Any slice of the set demonstrates the set: every slice of one staging
    // is encrypted to the same recipients.
    let ended_after = report.ended_after;
    let on_tape =
        |position: i64| ended_after.is_none_or(|k| u64::try_from(position).is_ok_and(|p| p <= k));
    let mut firsts: Vec<(&envelope::ManifestUnit, &envelope::ManifestSlice, i64)> = manifest
        .units
        .iter()
        .filter_map(|unit| {
            unit.slices
                .iter()
                .filter_map(|s| Some((s, s.tape_position.filter(|&p| on_tape(p))?)))
                .min_by_key(|(s, _)| s.number)
                .map(|(first, position)| (unit, first, position))
        })
        .collect();
    firsts.sort_by_key(|&(_, _, position)| position);

    for (unit, first, position) in firsts {
        // The stage set whose first slice IS the one about to be read (issue
        // #379): a Version can have several stage sets, and attesting one
        // from another's slice header would record a claim no slice of it
        // demonstrated.
        let stage_set_id: Option<i64> = conn
            .query_row(
                "SELECT ss.id FROM stage_sets ss
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 JOIN units u ON u.id = s.unit_id
                 JOIN stage_slices sl ON sl.stage_set_id = ss.id
                 WHERE u.uuid = ?1 AND s.version = ?2
                   AND sl.slice_number = ?3 AND sl.sha256_encrypted = ?4
                   AND ss.origin = 'rebuilt' AND ss.key_fingerprints IS NULL
                 LIMIT 1",
                params![
                    unit.uuid,
                    unit.snapshot_version,
                    first.number,
                    first.sha256_encrypted
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(stage_set_id) = stage_set_id else {
            continue; // already has a receipt (from the tape, or an earlier attestation)
        };

        let mut head = Vec::new();
        if let Err(e) = store.read_file_head(position as u32, ATTEST_HEAD_BYTES, &mut head) {
            tracing::warn!(unit = %unit.name, position, error = %e,
                "attest: could not read the slice header; leaving coverage unknown");
            report.escrow_attest_unreadable += 1;
            continue;
        }
        let opened = age::Decryptor::new_buffered(Cursor::new(head))
            .and_then(|d| d.decrypt(std::iter::once(escrow_id as &dyn age::Identity)));
        match opened {
            Ok(_) => {
                // Autocommit, and guarded: a receipt is never overwritten,
                // and the rows it completes committed before any tape read.
                conn.execute(
                    "UPDATE stage_sets SET key_fingerprints = ?1
                     WHERE id = ?2 AND key_fingerprints IS NULL",
                    params![receipt, stage_set_id],
                )?;
                report.attested += 1;
            }
            Err(age::DecryptError::NoMatchingKeys) => {
                tracing::warn!(unit = %unit.name, position,
                    "attest: the escrow key is not a recipient of this slice, so it cannot \
                     attest this stage set; coverage stays unknown");
                report.escrow_attest_not_recipient += 1;
            }
            Err(e) => {
                tracing::warn!(unit = %unit.name, position, error = %e,
                    "attest: slice header did not parse; leaving coverage unknown");
                report.escrow_attest_unparseable += 1;
            }
        }
    }
    Ok(())
}

/// Open every envelope the front index names, skipping the ones this key is
/// not a recipient of.
///
/// A tenant envelope that will not open is routine and silent — an operator
/// key opens all of them, but running with a tenant key opens exactly one.
/// The operator envelope failing to open is the one case worth a specific
/// diagnosis, because it is what a tenant key looks like from here.
///
/// Every envelope has a backup copy (`volume-format-v3.md` §1.3: the
/// operator's since v2's first write, each tenant's since 1.1.0), the same
/// bytes under the same front-index hash. A backup is opened only when the
/// envelope it copies could not be — it did not read, did not match the
/// front index's hash, or did not decrypt — and is skipped once a copy with
/// its hash has opened or, its bytes matching that hash, proved the key is
/// not a recipient. A copy that failed is an error only when no copy with
/// its hash opened by the end of the walk.
/// The HEIR's recipe, and the reason it is a function rather than an inline
/// string: it names a command, a flag and a FILENAME, and all three are
/// facts about other modules that can drift. Issue #214's sibling sweep
/// found two of the three already wrong — `restore raw-volume` takes `--to`,
/// not `--dest`, and the dumped file is named from the zone's own
/// `type_label` (`restore_sh`), so `0002_restore_script.bin` never existed.
///
/// This message is printed when the supplied key opens no operator envelope,
/// i.e. the operator key is gone and a tenant is recovering their own data
/// with no catalog. It is read exactly once, mid-disaster, by someone who
/// cannot ask anyone what the right spelling was.
///
/// The filename is DERIVED from `ZoneKind::RestoreSh::type_label()` and the
/// `{:04}_{}.bin` shape `raw::dump` uses, so renaming the zone updates this
/// message instead of silently re-breaking it.
fn tenant_key_refusal_message() -> String {
    // Position 2 is fixed by the format itself (`volume-format-v3.md` §1: 0 ID
    // thunk, 1 system guide, 2 RESTORE.sh, 3 front index) and is pinned by
    // `tests/on_tape_golden.rs`, so it is a literal. The LABEL is the half
    // that drifted, so it is derived.
    let restore_sh = format!(
        "{:04}_{}.bin",
        2,
        crate::volume::layout_model::ZoneKind::RestoreSh.type_label()
    );
    // Issue #417: `--only restore_sh` — the bare command dumps every file,
    // a terabyte on a full cartridge, to fetch a 50 KB script. File 1's own
    // two-line `mt`/`dd` recipe needs no tapectl at all.
    format!(
        "{TENANT_KEY_REFUSAL_LEAD}\n\n\
         A tenant key restores that tenant's own data without a catalog at \
         all: run RESTORE.sh from tape file 2 —\n\n    \
         tapectl restore raw-volume --device DEV --to DIR --only restore_sh\n    \
         bash DIR/{restore_sh} --restore --unit UNIT --key KEYFILE --to NEWDIR\n\n\
         NEWDIR is a different directory from DIR: DIR now holds the dumped \
         script, and RESTORE.sh refuses a --to that is not empty before it \
         reads the tape. NEWDIR may be empty or not exist yet.\n\n\
         or, with no tapectl, as the tape's own guide (file 1) says:\n\n    \
         mt -f DEV rewind && mt -f DEV fsf 2\n    \
         dd if=DEV bs=512k | tr -d '\\0' > RESTORE.sh\n\n\
         `catalog rebuild` reconstructs the operator's catalog and needs the \
         operator's view of the tape."
    )
}

/// The front-index kinds that are envelopes: every primary and its backup
/// (`volume-format-v3.md` §1.3).
fn is_envelope_label(label: &str) -> bool {
    matches!(
        label,
        "tenant_envelope"
            | "operator_envelope"
            | "operator_envelope_backup"
            | "tenant_envelope_backup"
    )
}

/// What [`open_all_envelopes`] found: the envelopes that opened, and the
/// ones no copy of which could be read (issue #451).
struct EnvelopeWalk {
    opened: Vec<OpenedEnvelope>,
    unreadable: Vec<UnreadableEnvelope>,
}

/// An envelope whose primary and every backup copy failed to read, match the
/// front index's hash, or decrypt.
#[derive(Debug, Clone)]
struct UnreadableEnvelope {
    /// The front-index kind of the first copy that failed.
    type_label: String,
    position: i32,
    /// The positions of its backup copies, which failed too.
    backup_positions: Vec<i32>,
    /// What went wrong, worded as the refusal that names it.
    message: String,
}

impl UnreadableEnvelope {
    /// The operator envelope is the one the rebuild cannot do without.
    fn is_operator(&self) -> bool {
        crate::volume::envelope::is_operator_label(&self.type_label)
    }

    /// One line for the report: which envelope, where, and why.
    fn describe(&self) -> String {
        let backups = if self.backup_positions.is_empty() {
            "no backup copy".to_string()
        } else {
            format!(
                "backup copy at position {} too",
                self.backup_positions
                    .iter()
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        format!(
            "{} at position {} ({backups}): {}",
            self.type_label, self.position, self.message
        )
    }
}

/// Group the failed copies by front-index hash, in tape order: one
/// [`UnreadableEnvelope`] per envelope, its first copy the primary.
fn unreadable_envelopes(
    failed: Vec<(String, i32, String, TapectlError)>,
) -> Vec<UnreadableEnvelope> {
    let mut keys: Vec<String> = Vec::new();
    for (key, ..) in &failed {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys.into_iter()
        .map(|key| {
            let group: Vec<_> = failed.iter().filter(|(k, ..)| k == &key).collect();
            let (_, position, type_label, e) = group[0];
            let backups = &group[1..];
            let message = if backups.is_empty() {
                format!(
                    "the {type_label} at position {position} could not be opened, \
                     and the tape holds no other copy of it: {e}"
                )
            } else {
                let at: Vec<String> = backups.iter().map(|(_, p, ..)| p.to_string()).collect();
                let why: Vec<String> = backups.iter().map(|(.., e)| e.to_string()).collect();
                format!(
                    "the {type_label} at position {position} could not be opened, \
                     and neither could its backup copy at position {}: {e}; the backup: {}",
                    at.join(", "),
                    why.join("; ")
                )
            };
            UnreadableEnvelope {
                type_label: type_label.clone(),
                position: *position,
                backup_positions: backups.iter().map(|(_, p, ..)| *p).collect(),
                message,
            }
        })
        .collect()
}

fn open_all_envelopes(
    store: &mut dyn Store,
    entries: &[format::ParsedIndexEntry],
    identities: &[AnyIdentity],
    scratch: &Path,
) -> Result<EnvelopeWalk> {
    let mut out = Vec::new();
    let mut operator_refused = false;
    // Front-index hashes of the copies already settled: one opened, or the
    // key proved not a recipient. A later copy with the same hash is the
    // same bytes and would only duplicate (or repeat) that answer. Both
    // outcomes are answers about the KEY only because `open_envelope` checks
    // the bytes against that hash before age sees them: a copy that does not
    // match is `Failed`, whatever age would have said, since age reports a
    // damaged recipient stanza as `NoMatchingKeys`.
    let mut settled: HashSet<String> = HashSet::new();
    // Copies that failed (hash, position, kind, why), in tape order: an
    // error only if no copy with that hash opens by the end of the walk.
    let mut failed: Vec<(String, i32, String, TapectlError)> = Vec::new();

    for entry in entries {
        if !is_envelope_label(&entry.type_label) {
            continue;
        }
        // An envelope with no recorded hash cannot be paired with a copy;
        // it is its own key, by position.
        let copy_key = entry
            .sha256_encrypted
            .clone()
            .unwrap_or_else(|| format!("@{}", entry.position));
        if settled.contains(&copy_key) {
            continue;
        }

        match envelope::open_envelope(store, entry, identities, scratch) {
            Ok(env) => {
                if entry.type_label.ends_with("_backup") {
                    tracing::warn!(
                        position = entry.position,
                        type_label = %entry.type_label,
                        "rebuild: opened the backup copy of an envelope that could not be used"
                    );
                }
                failed.retain(|(k, ..)| k != &copy_key);
                settled.insert(copy_key);
                out.push(env);
            }
            Err(OpenError::NoMatchingKey) => {
                if entry.type_label.starts_with("operator_envelope") {
                    operator_refused = true;
                }
                tracing::debug!(
                    position = entry.position,
                    type_label = %entry.type_label,
                    "rebuild: key is not a recipient of this envelope, skipping"
                );
                failed.retain(|(k, ..)| k != &copy_key);
                settled.insert(copy_key);
            }
            Err(OpenError::Failed(e)) => {
                // A damaged or unreadable copy: its backup (further on, the
                // same hash) is the whole reason there are two, so carry on.
                tracing::warn!(
                    position = entry.position,
                    type_label = %entry.type_label,
                    error = %e,
                    "rebuild: envelope unreadable, falling back to its backup copy if it has one"
                );
                failed.push((copy_key, entry.position, entry.type_label.clone(), e));
            }
        }
    }

    // A key that opens no operator envelope is a tenant's: that is the
    // answer, whatever else on the tape is damaged.
    if operator_refused && !out.iter().any(|e| e.is_operator()) {
        return Err(TapectlError::Other(tenant_key_refusal_message()));
    }

    // Issue #451: an envelope whose every copy failed is DATA here, not an
    // error. Whether the rebuild can do without it depends on what the
    // operator envelope's `catalog.db` carries, which is not known until it
    // is open; the caller decides.
    Ok(EnvelopeWalk {
        opened: out,
        unreadable: unreadable_envelopes(failed),
    })
}

/// Map each unit's uuid to the tenant that owns it (#527: a unit is its
/// uuid, never its name).
///
/// From `catalog.db`'s `tenants`, the one file that states it; a unit it
/// does not name is taken from the tenant envelopes (the operator envelope
/// files every unit under the placeholder tenant `"operator"` and so cannot
/// answer this). The envelopes are still opened: they are how a tenant key
/// would be refused, and they are cheap.
fn tenant_index(opened: &[OpenedEnvelope], supplement: &Supplement) -> HashMap<String, String> {
    let mut map = supplement.tenant_of.clone();
    for env in opened {
        // By the envelope's kind, not its manifest's tenant string (#459): a
        // real tenant named `operator` owns its units like any other.
        if env.is_operator() {
            continue;
        }
        for unit in &env.manifest.units {
            map.entry(unit.uuid.clone())
                .or_insert_with(|| env.manifest.manifest.tenant.clone());
        }
    }
    map
}

/// The facts only the operator envelope's `catalog.db` (#83) carries.
///
/// Keyed by what identifies them (#527, B14): a unit by its uuid, a version
/// by the unit's uuid and its number, and a staging by the unit's uuid and
/// the `stage_set_id` its `[[units]]` block states, which is the on-tape
/// `catalog.db`'s `stage_sets.id` (both are the writing catalog's id). Never
/// by name: keyed by name, a tape holding one unit in two stage sets gave
/// both the higher-id set's escrow receipt and slice size, so a set staged
/// before the escrow recipient was registered (a gap) read `covered`.
#[derive(Debug, Default)]
struct Supplement {
    /// (unit uuid, version) -> (source_path, total_size, file_count) of that
    /// snapshot.
    snapshots: HashMap<(String, i64), SnapshotFacts>,
    /// (unit uuid, stage_set_id) -> that stage set's slice_size.
    slice_size: HashMap<(String, i64), i64>,
    /// (unit uuid, version) -> that snapshot's id in `db`, whose file rows
    /// `ensure_files` streams one version at a time through `file_spans`
    /// (issue #413). A version with no rows on tape has no entry.
    file_snapshot: HashMap<(String, i64), i64>,
    /// The open `catalog.db`, when the tape carries one, and where each
    /// version's file rows lie in it.
    db: Option<(Connection, ontape_catalog::FileSpans)>,
    /// unit uuid -> owning tenant name, when `catalog.db` carries `tenants`.
    tenant_of: HashMap<String, String>,
    /// (unit uuid, stage_set_id) -> that stage set's recorded recipient list
    /// JSON, when `catalog.db` carries `stage_sets.key_fingerprints`.
    key_fingerprints: HashMap<(String, i64), String>,
    /// (unit uuid, stage_set_id) -> the staging's own row in `catalog.db`:
    /// the facts a rebuilt stage set records beside its slices (the tar
    /// stream's length, the compression, the writer's tar), which only the
    /// catalog knew until Layout 3 put them here (item 295).
    staging: HashMap<(String, i64), ontape_catalog::StageSetRow>,
}

#[derive(Debug, Clone)]
struct SnapshotFacts {
    source_path: String,
    snapshot_type: String,
    total_size: Option<i64>,
    file_count: Option<i64>,
    /// `catalog.db`'s id of the version, for its left-out rows.
    ontape_id: i64,
    taken_at: Option<String>,
    left_out_recorded: bool,
}

impl Supplement {
    /// Read every table but `files` via `ontape_catalog::read_all_but_files`,
    /// then derive exactly the maps `insert_all`/`tenant_index`/`ensure_*`
    /// consume, keyed by unit uuid (and version, or stage set id, where a
    /// fact is per-snapshot or per-staging; see [`Supplement`]). The
    /// `files` rows, nearly all of the file (about 250 MB of rows for a
    /// million-file tape), stay on disk until `ensure_files` streams each
    /// version's (issue #413).
    fn load(path: &Path) -> Result<Self> {
        let (db, cat) = ontape_catalog::read_all_but_files(path)?;
        let mut out = Supplement::default();

        let unit_uuid: HashMap<i64, String> =
            cat.units.iter().map(|u| (u.id, u.uuid.clone())).collect();
        let tenant_name: HashMap<i64, String> =
            cat.tenants.iter().map(|t| (t.id, t.name.clone())).collect();
        // snapshot id -> (owning unit's uuid, version), the stable key every
        // consumer below joins on.
        let snapshot_key: HashMap<i64, (String, i64)> = cat
            .snapshots
            .iter()
            .filter_map(|s| {
                unit_uuid
                    .get(&s.unit_id)
                    .map(|u| (s.id, (u.clone(), s.version)))
            })
            .collect();

        for s in &cat.snapshots {
            let Some(key) = snapshot_key.get(&s.id) else {
                continue;
            };
            let snapshot_type = s.snapshot_type.clone().ok_or_else(|| {
                TapectlError::Other(format!(
                    "catalog.db snapshots row {} has NULL snapshot_type",
                    s.id
                ))
            })?;
            out.snapshots.insert(
                key.clone(),
                SnapshotFacts {
                    source_path: s.source_path.clone(),
                    snapshot_type,
                    total_size: s.total_size,
                    file_count: s.file_count,
                    ontape_id: s.id,
                    taken_at: s.taken_at.clone(),
                    left_out_recorded: s.left_out_recorded,
                },
            );
        }

        for ss in &cat.stage_sets {
            let Some((uuid, _version)) = snapshot_key.get(&ss.snapshot_id) else {
                continue;
            };
            let slice_size = ss.slice_size.ok_or_else(|| {
                TapectlError::Other(format!(
                    "catalog.db stage_sets row {} has NULL slice_size",
                    ss.id
                ))
            })?;
            out.slice_size.insert((uuid.clone(), ss.id), slice_size);
            out.staging.insert((uuid.clone(), ss.id), ss.clone());
            if let Some(fp) = &ss.key_fingerprints {
                out.key_fingerprints
                    .insert((uuid.clone(), ss.id), fp.clone());
            }
        }

        // Only where each version's rows lie: `ensure_files` streams them.
        let spans = ontape_catalog::FileSpans::read(&db)?;
        out.file_snapshot = snapshot_key
            .into_iter()
            .filter(|(id, _)| spans.contains(*id))
            .map(|(id, key)| (key, id))
            .collect();
        out.db = Some((db, spans));

        for u in &cat.units {
            if let Some(tname) = tenant_name.get(&u.tenant_id) {
                out.tenant_of.insert(u.uuid.clone(), tname.clone());
            }
        }

        Ok(out)
    }
}

/// How far a found row's `sealed_at` may sit from the seal marker's before
/// the rebuild reports them as disagreeing (issue #305). They are two clocks
/// on one host a few seconds apart: the marker's is taken as it is
/// generated, the row's when `seal()` returns, after the marker and its
/// synchronous filemark are on tape. Ten minutes is far past that and far
/// short of any real disagreement (a different write, a different tape).
pub const SEALED_AT_TOLERANCE_SECS: i64 = 600;

/// The tape's own dates and data-file count (issue #305), in the catalog's
/// form.
#[derive(Debug, Clone, Default)]
struct TapeDates {
    written_at: Option<String>,
    sealed_at: Option<String>,
    load_count_at_write: Option<i64>,
    data_files: i64,
    /// The front index's `sha256_encrypted` for the `restore_sh` entry (an
    /// unencrypted file: the hash of the script itself). Read from the index
    /// the rebuild already holds; no tape read (#548, D18).
    restore_sh_sha256: Option<String>,
}

/// The `events.action` a rebuild records when it inserts a volume whose seal
/// it could not READ (#582): the volume is quarantined for that reason, which
/// the write and resume refusals read to say so.
pub const SEAL_UNREADABLE_EVENT: &str = "seal_unreadable";

/// The `events.action` a rebuild records when it finishes the record an
/// earlier rebuild began on a seal it could not read (ADR-0012 item 302, #582).
pub const SEAL_PROMOTED_EVENT: &str = "seal_promoted";

/// Whether `volume_id` carries a [`SEAL_UNREADABLE_EVENT`] that no later
/// [`SEAL_PROMOTED_EVENT`] has answered: a rebuild recorded it from a seal it
/// could not read, and no rebuild has read that seal since. Such a volume may
/// carry a SEALED tape (ADR-0012 #277, ADR-0003), so `volume write` and
/// `volume resume` refuse it whatever its `observed_condition`, and a clean
/// full verify does not clear its quarantine (#582, item 302). Keyed on the
/// events, never on the condition.
pub fn seal_unreadable_pending(conn: &Connection, volume_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events e
                       WHERE e.entity_type = 'volume' AND e.entity_id = ?1 AND e.action = ?2
                         AND NOT EXISTS(SELECT 1 FROM events p
                                        WHERE p.entity_type = 'volume' AND p.entity_id = ?1
                                          AND p.action = ?3 AND p.id > e.id))",
        params![volume_id, SEAL_UNREADABLE_EVENT, SEAL_PROMOTED_EVENT],
        |r| r.get(0),
    )?)
}

/// Whether a rebuild recorded `volume_id` as one whose seal it could not read
/// ([`SEAL_UNREADABLE_EVENT`]).
pub fn seal_unreadable_recorded(conn: &Connection, volume_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events
                       WHERE entity_type = 'volume' AND entity_id = ?1 AND action = ?2)",
        params![volume_id, SEAL_UNREADABLE_EVENT],
        |r| r.get(0),
    )?)
}

/// The `events.action` a rebuild logs on a volume for a version of the tape
/// it did not record as the catalog's (r33, the CTO's ruling of 2026-12-22).
/// `field` is the tape's unit uuid, a space and the tape's name for the unit;
/// `old_value` the version; `new_value` the verdict
/// ([`VersionConflict::verdict`]); `details` what was found. The log alone:
/// what is still open is a mark ([`crate::db::marks`]).
pub const VERSION_CONFLICT_EVENT: &str = "version_conflict";

/// The `events.action` of the rebuild that settles that mark: it found the
/// tape's version the same as the catalog's, and recorded it.
pub const VERSION_CONFLICT_SETTLED_EVENT: &str = "version_conflict_settled";

impl VersionConflict {
    /// The conflict `mark` is, or `None` for a mark of another kind and for
    /// one on a volume given up ([`crate::policy::coverage::given_up`]).
    /// Giving the volume up writes nothing to the mark, so a volume `volume
    /// unretire` returns to service has its marks again.
    pub(crate) fn of(mark: &crate::db::marks::OpenMark) -> Option<VersionConflict> {
        if mark.kind != crate::db::marks::Kind::VersionConflict || mark.given_up {
            return None;
        }
        Some(VersionConflict {
            volume: mark.label.clone()?,
            unit: mark.subject_name.clone(),
            unit_uuid: mark.subject.clone(),
            version: mark.version?,
            verdict: mark.verdict.clone(),
            details: mark.detail.clone(),
        })
    }
}

/// The conflicts still open: every volume's when `volume_id` is `None`.
pub fn version_conflicts_pending(
    conn: &Connection,
    volume_id: Option<i64>,
) -> Result<Vec<VersionConflict>> {
    let marks = crate::db::marks::open(conn, volume_id)?;
    Ok(marks.iter().filter_map(VersionConflict::of).collect())
}

/// A mark as a rebuild leaves it, on the volume `label`, for the tests of
/// the commands that read it: unit `photos` (uuid `uuid-other`) v3.
#[cfg(test)]
pub(crate) fn mark_for_test(conn: &Connection, label: &str, verdict: &str) {
    let id: i64 = conn
        .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
            r.get(0)
        })
        .unwrap();
    crate::db::marks::raise(
        conn,
        &crate::db::marks::Raise {
            kind: crate::db::marks::Kind::VersionConflict,
            volume_id: Some(id),
            subject: "uuid-other",
            subject_name: "photos",
            version: Some(3),
            verdict,
            detail: "1 path differs in size",
            by: "catalog rebuild",
        },
    )
    .unwrap();
}

/// Mark `found` on its volume, or, with `None`, settle the open mark of that
/// unit and version; either way log it. Nothing is written when the mark is
/// open with that verdict already: a second rebuild of the tape does not
/// double its mark, nor its event. Returns whether anything was written.
fn mark_version(
    tx: &Connection,
    volume_id: i64,
    label: &str,
    unit: &envelope::ManifestUnit,
    found: Option<(&str, &str)>,
) -> Result<bool> {
    use crate::db::marks;
    const BY: &str = "catalog rebuild";
    let version = unit.snapshot_version;
    let (written, action, verdict, details) = match found {
        Some((verdict, detail)) => (
            marks::raise(
                tx,
                &marks::Raise {
                    kind: marks::Kind::VersionConflict,
                    volume_id: Some(volume_id),
                    subject: &unit.uuid,
                    subject_name: &unit.name,
                    version: Some(version),
                    verdict,
                    detail,
                    by: BY,
                },
            )?,
            VERSION_CONFLICT_EVENT,
            verdict,
            detail,
        ),
        None => (
            marks::settle(
                tx,
                marks::Kind::VersionConflict,
                volume_id,
                &unit.uuid,
                version,
                BY,
            )?,
            VERSION_CONFLICT_SETTLED_EVENT,
            "same",
            "a rebuild of this tape found the version the same as the catalog's and recorded it",
        ),
    };
    if !written {
        return Ok(false);
    }
    crate::db::events::log_event(
        tx,
        "volume",
        volume_id,
        Some(label),
        action,
        Some(&format!("{} {}", unit.uuid, unit.name)),
        Some(&version.to_string()),
        Some(verdict),
        Some(details),
        None,
    )?;
    Ok(true)
}

/// What comparing a tape's version with the catalog's version of that number
/// found (r33).
enum Verdict {
    Same,
    /// Evidence of other content, in words.
    Differ(String),
    /// No such evidence, and no way to confirm: why.
    Unknown(String),
}

/// Compare the tape's `unit` version with the catalog's `snapshot_id`, by
/// the two snapshot rows' `file_count` and `total_size` and by the tape's
/// list of the version ([`files_db::compare_version`]).
///
/// DIFFER: a count or a size both state and disagree on (a size apart by the
/// unit's dotfile alone agrees: tapectl rewrites it), a path of the tape the
/// catalog's version lacks, or a path of another kind, size, link target or
/// sha256, or a path of the catalog's version the tape's list lacks (an
/// empty directory is one no count states). An mtime alone is never
/// evidence. UNKNOWN: either side has no list, or a regular file
/// has no sha256 on a side and some path's mtime moved (with every mtime
/// agreeing, the rule `stage create` trusts, #364, it is the same). A version
/// with no entry at all has no list to have: where the tape lists no file,
/// the catalog's version has no file row and both snapshot rows state
/// `file_count` 0, it is the same (review of r33, F1). A `purged` version of
/// the catalog has no list by design ([`judge_purged_version`]).
fn judge_version(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    supplement: &Supplement,
) -> Result<Verdict> {
    let key = (unit.uuid.clone(), unit.snapshot_version);
    let (count, size, purged): (Option<i64>, Option<i64>, bool) = tx.query_row(
        "SELECT file_count, total_size, status = 'purged' FROM snapshots WHERE id = ?1",
        params![snapshot_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let tape = supplement.snapshots.get(&key);
    if purged {
        let on_tape = tape.map_or((None, None), |f| (f.file_count, f.total_size));
        return Ok(judge_purged_version((count, size), on_tape));
    }
    let list = match (supplement.db.as_ref(), supplement.file_snapshot.get(&key)) {
        (Some((db, spans)), Some(&ontape)) => Some(spans.stream(db, ontape, |entries| {
            files_db::compare_version(tx, snapshot_id, entries)
        })?),
        _ => None,
    };
    let mut differs = Vec::new();
    if let (Some(c), Some(t)) = (count, tape.and_then(|f| f.file_count)) {
        if c != t {
            differs.push(format!(
                "the catalog's version has {c} entries, this tape's {t}"
            ));
        }
    }
    if let (Some(c), Some(t)) = (size, tape.and_then(|f| f.total_size)) {
        if c != t && Some(c - t) != list.as_ref().map(|l| l.dotfile_delta) {
            differs.push(format!(
                "the catalog's version is {c} bytes, this tape's {t}"
            ));
        }
    }
    if let Some(l) = list.as_ref().filter(|l| l.only_on_tape + l.changed > 0) {
        differs.push(format!(
            "{} of this tape's paths are not in the catalog's version and {} differ in kind, \
             size, link target or sha256 (the first: {})",
            l.only_on_tape,
            l.changed,
            l.examples.join(", ")
        ));
    }
    // Review of r33, S2: with a list on both sides, every row of the
    // catalog's version is one the tape's list names.
    if let Some(l) = list
        .as_ref()
        .filter(|l| l.tape_rows > 0 && l.only_in_catalog != 0)
    {
        differs.push(match l.only_in_catalog {
            1 => "1 path of the catalog's version is not on this tape".to_string(),
            n if n > 1 => format!("{n} paths of the catalog's version are not on this tape"),
            _ => {
                "this tape's list names a path of the catalog's version more than once".to_string()
            }
        });
    }
    if !differs.is_empty() {
        return Ok(Verdict::Differ(differs.join("; ")));
    }
    // An empty version, staged once per tape: nothing to list on either
    // side, and both rows say that is all of it.
    let empty_on_both = list.is_none()
        && supplement.db.is_some()
        && count == Some(0)
        && tape.and_then(|f| f.file_count) == Some(0)
        && !tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM file_versions WHERE snapshot_id = ?1)",
            params![snapshot_id],
            |r| r.get::<_, bool>(0),
        )?;
    Ok(match list {
        None if empty_on_both => Verdict::Same,
        None => Verdict::Unknown("this tape's catalog.db lists no files for it".to_string()),
        Some(l) if l.tape_rows == 0 || l.catalog_rows == 0 => {
            Verdict::Unknown("one side lists no files for the version".to_string())
        }
        Some(l) if l.unhashed > 0 && l.mtime_moved > 0 => Verdict::Unknown(format!(
            "{} files have no sha256 on one side, and {} paths have another mtime",
            l.unhashed, l.mtime_moved
        )),
        Some(_) => Verdict::Same,
    })
}

/// [`judge_version`] of a version `snapshot purge` took the file list of: by
/// `(file_count, total_size)` alone, the catalog's and the tape's. Another
/// count is other content. Both the same is the same version. A size apart
/// at one count may be the unit's dotfile, which tapectl rewrites, and there
/// is no list to say so: that, or a figure not stated, cannot be told.
fn judge_purged_version(
    (count, size): (Option<i64>, Option<i64>),
    (tape_count, tape_size): (Option<i64>, Option<i64>),
) -> Verdict {
    let purged = "the catalog's version is purged and has no file list";
    match (count, tape_count, size, tape_size) {
        (Some(c), Some(t), ..) if c != t => Verdict::Differ(format!(
            "the catalog's version has {c} entries, this tape's {t}"
        )),
        (Some(_), Some(_), Some(c), Some(t)) if c == t => Verdict::Same,
        (Some(_), Some(_), Some(c), Some(t)) => Verdict::Unknown(format!(
            "{purged}, and it is {c} bytes, this tape's {t}: the unit's dotfile alone may be \
             the difference"
        )),
        _ => Verdict::Unknown(format!(
            "{purged}, and the file count or the size is not stated on both sides"
        )),
    }
}

/// ADR-0012 item 302 (#582): whether a found volume row is still exactly what
/// a rebuild that could not read the tape's seal recorded, so that a rebuild
/// that reads the seal cleanly may finish it. It is, only when ALL hold:
///
/// 1. the row is `initialized` and `quarantined`, as that rebuild left it
///    (the quarantine is what a clean full `volume verify` clears, and what
///    `volume retire` and any other command moves the status past);
/// 2. it carries a [`SEAL_UNREADABLE_EVENT`], the rebuild's own mark that it
///    wrote the row (an operator's or a write's `initialized` row has none);
/// 3. no event on the volume came after the last such event except a
///    `catalog_rebuild`'s, a rebuild's own version mark
///    ([`VERSION_CONFLICT_EVENT`]) or a failed verify's `verify_quarantined` (a write,
///    resume, retire, edit or adoption each log one; a verify changes nothing
///    on such a row, since it never clears this quarantine), so nothing has
///    acted on the row since;
/// 4. every write on it is still `aborted` and every position of those writes
///    still `pending`, as `ensure_write` and `ensure_position` left them for
///    an unsealed reading (a write or an adoption changes them).
///
/// Every other found row is never edited (#158, #360).
fn unreadable_seal_row_unchanged(
    conn: &Connection,
    volume_id: i64,
    status: &str,
    condition: &str,
) -> Result<bool> {
    if status != "initialized" || condition != "quarantined" {
        return Ok(false);
    }
    let last_mark: Option<i64> = conn.query_row(
        "SELECT MAX(id) FROM events
         WHERE entity_type = 'volume' AND entity_id = ?1 AND action = ?2",
        params![volume_id, SEAL_UNREADABLE_EVENT],
        |r| r.get(0),
    )?;
    let Some(last_mark) = last_mark else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM events
                           WHERE entity_type = 'volume' AND entity_id = ?1 AND id > ?2
                             AND action NOT IN ('catalog_rebuild', 'catalog_rebuild_unchanged',
                                                'verify_quarantined', 'version_conflict',
                                                'version_conflict_settled'))
            AND NOT EXISTS(SELECT 1 FROM writes WHERE volume_id = ?1 AND status <> 'aborted')
            AND NOT EXISTS(SELECT 1 FROM write_positions wp
                           JOIN writes w ON w.id = wp.write_id
                           WHERE w.volume_id = ?1 AND wp.status <> 'pending')",
        params![volume_id, last_mark],
        |r| r.get(0),
    )?)
}

// The seal's judgement is the tape map's (ADR-0012 item 343).
use crate::volume::tape_map::LocatedSeal;

/// What the tape says about when it was written: File 0's provenance (already
/// in hand) and the seal marker's `sealed_at`, which only a seal that bound
/// this tape's front index gives ([`tape_map::judge_seal_by_both_plans`]). Every failure is an
/// absence: a File 0 without the keys rebuilds as it always did, with those
/// dates unknown.
fn tape_dates(
    thunk_text: &str,
    entries: &[format::ParsedIndexEntry],
    seal: &format::SealVerdict,
    // #420: a short seal's `ended_after`; the slices after it are not on
    // the tape, so they are not its data files.
    ended_after: Option<u32>,
) -> TapeDates {
    let provenance = format::parse_id_thunk_provenance(thunk_text).unwrap_or_default();
    let sealed_at = match seal {
        format::SealVerdict::Sealed(seal) => format::catalog_timestamp(&seal.sealed_at),
        _ => None,
    };
    TapeDates {
        written_at: provenance
            .created_at
            .as_deref()
            .and_then(format::catalog_timestamp),
        sealed_at,
        load_count_at_write: provenance.load_count_at_write,
        data_files: entries
            .iter()
            .filter(|e| {
                matches!(
                    crate::volume::layout_model::ZoneKind::from_type_label(&e.type_label),
                    Some(crate::volume::layout_model::ZoneKind::Slice { .. })
                ) && ended_after.is_none_or(|k| i64::from(e.position) <= i64::from(k))
            })
            .count() as i64,
        restore_sh_sha256: entries
            .iter()
            .find(|e| {
                matches!(
                    crate::volume::layout_model::ZoneKind::from_type_label(&e.type_label),
                    Some(crate::volume::layout_model::ZoneKind::RestoreSh)
                )
            })
            .and_then(|e| e.sha256_encrypted.clone()),
    }
}

/// Whether a catalog `sealed_at` and the seal marker's agree to within
/// [`SEALED_AT_TOLERANCE_SECS`]. A value that does not parse as the
/// catalog's form disagrees: it is not a seal time this rebuild can vouch for.
fn sealed_at_agrees(recorded: &str, tape: &str) -> bool {
    let parse = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok();
    match (parse(recorded), parse(tape)) {
        (Some(a), Some(b)) => (a - b).num_seconds().abs() <= SEALED_AT_TOLERANCE_SECS,
        _ => false,
    }
}

/// Insert every missing row for one cartridge. Called inside a transaction:
/// a rebuild that fails partway leaves the catalog exactly as it found it,
/// rather than half-knowing a tape.
#[allow(clippy::too_many_arguments)]
fn insert_all(
    tx: &Connection,
    label: &str,
    uuid: &str,
    meta: &format::IdThunkVolumeMeta,
    dates: &TapeDates,
    operator: &EnvelopeManifest,
    tenant_of: &HashMap<String, String>,
    fallback_tenant: &str,
    backend_name: Option<&str>,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<Inserted> {
    // Resolved the same way `cli::volume::volume_import` does, falling
    // back to the type string — never an invented name like "rebuilt", which
    // would put a backend in the catalog that no config declares.
    let backend_name = backend_name.unwrap_or("lto");
    #[allow(clippy::type_complexity)]
    let existing: Option<(i64, String, String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT id, status, observed_condition, sealed_at, ended_after
             FROM volumes WHERE label = ?1",
            params![label],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    // Issue #458: what this run read of the seal. Everything it inserts below
    // is `sealed`/`completed` only on a seal that bound the front index.
    let sealed = report.unsealed_reason.is_none();
    // #420: where a sealed tape ended. `None` is a full seal (or no seal).
    let ended_after: Option<i64> = report
        .ended_after
        .filter(|_| sealed)
        .and_then(|k| i64::try_from(k).ok());
    // Item 302: set when this run finishes a row an unreadable seal left.
    let mut promote = false;
    let volume_id = match existing {
        Some((id, status, condition, recorded_sealed_at, recorded_ended_after)) => {
            report.found_volume_status = Some(status.clone());
            // Issue #305: the third report-only fact. Never edited (#158).
            if let (Some(recorded), Some(tape)) = (&recorded_sealed_at, &dates.sealed_at) {
                if !sealed_at_agrees(recorded, tape) {
                    report.volume_sealed_at_mismatch = Some(recorded.clone());
                }
            }
            // #420: where the tape ended. A row with no seal recorded and no
            // ending of its own (the #360 lost write: `initialized`, its
            // seal never recorded) takes the tape's: `volume verify` reads
            // the seal at `ended_after + 1` (§1.2 rule 6, §5), and without
            // it the verify `volume resume`'s adoption needs could never
            // pass. That is a fact about the tape, not a status (#158). A
            // row that recorded its seal keeps its own ending, reported when
            // it disagrees.
            if sealed {
                match (recorded_sealed_at.is_some(), recorded_ended_after) {
                    (false, None) => {
                        if let Some(k) = ended_after {
                            tx.execute(
                                "UPDATE volumes SET ended_after = ?2
                                 WHERE id = ?1 AND sealed_at IS NULL AND ended_after IS NULL",
                                params![id, k],
                            )?;
                            report.ended_after_recorded = true;
                        }
                    }
                    (_, recorded) if recorded != ended_after => {
                        report.volume_ended_after_mismatch =
                            Some(recorded.map_or_else(|| "none".to_string(), |k| k.to_string()));
                    }
                    _ => {}
                }
            }
            // Same tape, same evidence — but a row this rebuild merely
            // FOUND is never edited (issue #158). `sealed`/`ok` is what the
            // `None` arm below would have inserted for a sealed tape, so
            // anything else is a fact worth surfacing: an imported `active`
            // row, for instance. Reported, not repaired — see
            // `RebuildReport::volume_status_mismatch`. (For an UNSEALED tape
            // the found row is the report's `found_volume_status` and
            // `unsealed_reason`; the two are not the same question.)
            // ADR-0012 item 302 (#582): the one found row a rebuild changes.
            // A row an earlier rebuild recorded from a seal it could not read,
            // and nothing has touched since, is finished by a rebuild that
            // reads the seal: `sealed`, as a first rebuild with the seal read
            // would have recorded it. Every other row is left alone (#158).
            if sealed && unreadable_seal_row_unchanged(tx, id, &status, &condition)? {
                tx.execute(
                    "UPDATE volumes SET status = 'sealed', observed_condition = 'ok',
                            sealed_at = ?2, last_write = ?2, num_data_files = ?3,
                            ended_after = ?4
                     WHERE id = ?1",
                    params![id, dates.sealed_at, dates.data_files, ended_after],
                )?;
                crate::db::events::log_event(
                    tx,
                    "volume",
                    id,
                    Some(label),
                    SEAL_PROMOTED_EVENT,
                    Some("status"),
                    Some("initialized"),
                    Some("sealed"),
                    Some(
                        "the seal now reads, and the row is still the one an earlier rebuild \
                         recorded from a seal it could not read (ADR-0012 item 302): sealed, \
                         quarantine cleared, writes and positions as a sealed tape's",
                    ),
                    None,
                )?;
                report.seal_promoted = true;
                promote = true;
            } else if status != "sealed" {
                // #582: with the seal read cleanly, a found row that already
                // holds `aborted` writes is the shape an EARLIER rebuild left
                // when it could not read the seal. This run does not edit it
                // (#158), and `volume resume` will refuse it; the CLI says so.
                if sealed && status == "initialized" {
                    report.found_writes_aborted = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM writes WHERE volume_id = ?1
                                       AND status = 'aborted')",
                        params![id],
                        |r| r.get(0),
                    )?;
                }
                report.volume_status_mismatch = Some(status);
            }
            // Issue #242: the sibling check for `observed_condition` — most
            // often a `quarantined` one a failed `volume verify` produced
            // on purpose. Independent of the status check above: since the
            // 2026-09-17 amendment a verify-quarantined row stays `sealed`,
            // so only THIS check catches it.
            if condition != "ok" && !promote {
                report.volume_condition_mismatch = Some(condition);
            }
            id
        }
        None => {
            // Issue #305: dated by the tape, not by the rebuild. File 0's
            // `created_at` is when the write was planned — the closest the
            // medium comes to when it began, and before it the volume was
            // never written — so it stands for both `created_at` and
            // `first_write`. The seal marker's `sealed_at` is the tape's last
            // timestamp: the confirm that sets a live write's `last_write`
            // leaves no mark on the tape. With no date on the tape,
            // `created_at` keeps its default (now) and the rest stay NULL.
            //
            // `num_data_files` is exact: the front index lists every slice.
            // `bytes_written` is NOT reconstructed: the live writer stores
            // block-padded bytes and the write's block size is not on the
            // tape, so any figure here would depend on the rebuilding
            // machine (#305's coordinator note). It stays 0, as before.
            //
            // Issue #458: `sealed` only on a seal marker that was read and
            // bound the front index. Without one this is the catalog's own
            // shape for an aborted write: `initialized`, no seal recorded,
            // no data file proven (`num_data_files` 0 — the front index
            // lists the plan, not what was laid down).
            //
            // #420: a short seal's `ended_after` is recorded with the seal
            // (migration 038), and `num_data_files` counts only the slices
            // at or before it ([`tape_dates`]).
            //
            // The label is the tape's word: the rule every other way in asks
            // of one is asked here too, before the schema's own floor.
            crate::naming::validate_volume_label(label).map_err(|e| {
                TapectlError::Other(format!(
                    "the tape's File 0 gives a label this catalog cannot record: {e}. Nothing \
                     was recorded"
                ))
            })?;
            tx.execute(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                      capacity_bytes, mam_capacity_bytes, has_manifest, status,
                                      created_at, first_write, sealed_at, last_write,
                                      num_data_files, ended_after, restore_sh_sha256)
                 VALUES (?1, ?2, 'lto', ?3, ?4, ?5, ?6, 1, ?10,
                         COALESCE(?7, datetime('now')), ?7, ?8, ?8, ?9, ?11, ?12)",
                params![
                    label,
                    uuid,
                    backend_name,
                    meta.media_type,
                    meta.nominal_capacity_bytes,
                    meta.mam_capacity_bytes,
                    dates.written_at,
                    dates.sealed_at,
                    if sealed { dates.data_files } else { 0 },
                    if sealed { "sealed" } else { "initialized" },
                    ended_after,
                    dates.restore_sh_sha256,
                ],
            )?;
            report.volume_inserted = true;
            let id = tx.last_insert_rowid();
            // #582: a seal that could not be read is not a seal that is
            // absent. The row is the aborted write's shape (nothing counts),
            // and `quarantined` so that `volume write` and `volume resume`
            // refuse it as the unsealed tape they would otherwise take it
            // for; the event says why, for the refusal's words.
            if report.seal_read_failed {
                tx.execute(
                    "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
                    params![id],
                )?;
                crate::db::events::log_event(
                    tx,
                    "volume",
                    id,
                    Some(label),
                    SEAL_UNREADABLE_EVENT,
                    Some("observed_condition"),
                    Some("ok"),
                    Some("quarantined"),
                    report.unsealed_reason.as_deref(),
                    None,
                )?;
            }
            id
        }
    };

    let mut sets = Vec::with_capacity(operator.units.len());
    let mut promoted: Vec<Promotion> = Vec::new();
    for unit in &operator.units {
        // Resolve the unit BEFORE touching `tenants`: a unit the catalog
        // already knows keeps the tenant it already has, and creating that
        // tenant first would leave an orphan row behind for a unit whose
        // ownership was never in question.
        //
        // A unit is its uuid (ADR-0012 item 249, #527): a block whose name
        // the catalog gives a unit of another uuid is another unit, refused
        // here, before anything of it is written, and no copy is counted for
        // it. Only this block: the rest of the tape rebuilds.
        let unit_id = match existing_unit(tx, unit)? {
            UnitMatch::Uuid(id) => {
                // Review 15 Q12 (SC2-1): compared, reported, never edited.
                let (catalog_name, catalog_tenant): (String, String) = tx.query_row(
                    "SELECT u.name, t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
                     WHERE u.id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let tape_tenant = tenant_of.get(&unit.uuid).cloned();
                let differs = catalog_name != unit.name
                    || tape_tenant.as_ref().is_some_and(|t| *t != catalog_tenant);
                if differs && !report.units_disagreeing.iter().any(|d| d.uuid == unit.uuid) {
                    report.units_disagreeing.push(DisagreeingUnit {
                        uuid: unit.uuid.clone(),
                        version: unit.snapshot_version,
                        catalog_name,
                        tape_name: unit.name.clone(),
                        catalog_tenant,
                        tape_tenant,
                    });
                }
                id
            }
            UnitMatch::NameOfAnother { catalog_uuid } => {
                let refused = RefusedUnit {
                    unit: unit.name.clone(),
                    version: unit.snapshot_version,
                    tape_uuid: unit.uuid.clone(),
                    catalog_uuid,
                };
                // r33 ruling 5: under the same mark, with its own reason.
                let why = refused.describe();
                mark_version(tx, volume_id, label, unit, Some(("refused", &why)))?;
                report.refused_units.push(refused);
                continue;
            }
            UnitMatch::None => {
                let tenant_name = match tenant_of.get(&unit.uuid) {
                    Some(t) => t.clone(),
                    None => {
                        report.units_without_tenant_envelope.push(unit.name.clone());
                        fallback_tenant.to_string()
                    }
                };
                let tenant_id = ensure_tenant(tx, &tenant_name, report)?;
                insert_unit(tx, unit, tenant_id, report)?
            }
        };
        // r33: a version the catalog already holds is this tape's only when
        // its content is. Otherwise nothing of it is recorded, as for a
        // refused unit, and the rest of the tape rebuilds.
        let version = version_is_the_catalogs(
            tx,
            &operator.units,
            unit,
            unit_id,
            volume_id,
            label,
            supplement,
            report,
        )?;
        if version == TapesVersion::Refused {
            continue;
        }
        // Every block splits three ways, by its positions and the seal
        // (`volume-format-v3.md` §5.3, ADR-0012 items 130 and 288): `completed`
        // when the tape holds every slice of the staging, `range` when it
        // holds some, and no row when it holds none ([`tape_split`]).
        let written = tape_split(unit, sealed, ended_after);
        match written {
            Written::Unwritten => {
                let name = format!("{} v{}", unit.name, unit.snapshot_version);
                if held_in_part(unit) {
                    report.unwritten_spanning_units.push(name.clone());
                }
                report.unwritten_units.push(name);
            }
            Written::Range {
                first_slice,
                last_slice,
            } => report.range_units.push(RebuiltRange {
                unit: unit.name.clone(),
                version: unit.snapshot_version,
                first_slice,
                last_slice,
                num_slices: unit.slices.len() as i64,
            }),
            Written::Completed | Written::Aborted => {}
        }

        let (snapshot_id, snapshot_inserted) =
            ensure_snapshot(tx, unit, unit_id, supplement, report)?;
        if version == TapesVersion::Same {
            ensure_version_facts(tx, unit, snapshot_id, snapshot_inserted, supplement, report)?;
        }
        let stage_set_id = ensure_stage_set(
            tx,
            &operator.units,
            unit,
            snapshot_id,
            volume_id,
            supplement,
            report,
        )?;

        let mut slice_ids = Vec::with_capacity(unit.slices.len());
        for slice in &unit.slices {
            slice_ids.push((slice, ensure_slice(tx, unit, slice, stage_set_id, report)?));
        }

        // A staging the tape holds none of has no write on it, and so no
        // positions: its slices stay staged for another tape (item 288).
        if written != Written::Unwritten {
            let write_id = ensure_write(tx, stage_set_id, snapshot_id, volume_id, written, report)?;
            if promote {
                finish_write(tx, write_id, snapshot_id, written)?;
            }
            for (slice, slice_id) in slice_ids {
                let laid_down = sealed && slice_on_tape(slice, ended_after);
                ensure_position(tx, write_id, slice_id, slice, laid_down, promote, report)?;
            }
        } else if promote {
            // The earlier rebuild could not know this tape holds none of the
            // staging and recorded an `aborted` write; a sealed rebuild has no
            // row for it (item 288).
            drop_aborted_write(tx, stage_set_id, volume_id)?;
        }
        // X24: after the positions, which are what the rule reads. The order
        // matters: the volume row is written at the top of this function, so
        // a tape this run records `sealed` is a sealed volume by the time the
        // rule is asked; a found row keeps the status it had (#158), and
        // counts only if that is `sealed`. Item 144's promotion serves any
        // unit (item 288): the rule itself says whether a version is whole.
        promote_spanning_version(
            tx,
            unit,
            snapshot_id,
            stage_set_id,
            snapshot_inserted,
            report,
            &mut promoted,
        )?;

        if version != TapesVersion::Merged {
            ensure_files(tx, unit, snapshot_id, supplement, report)?;
        }
        // The staging's file table and id map, from the operator envelope's
        // `catalog.db` and from nowhere else (T4.9; #557, #564). After
        // `ensure_files`, so that the version's paths keep the order the
        // writing catalog interned them in.
        ensure_tables(tx, unit, stage_set_id, supplement, report)?;
        sets.push(RebuiltSet {
            stage_set_id,
            unit_name: unit.name.clone(),
            unit_uuid: unit.uuid.clone(),
            version: unit.snapshot_version,
            in_part: matches!(written, Written::Range { .. }) || held_in_part(unit),
            num_slices: unit.slices.len() as i64,
            held_here: unit
                .slices
                .iter()
                .filter(|s| sealed && slice_on_tape(s, ended_after))
                .map(|s| s.number)
                .collect(),
        });
    }

    Ok(Inserted {
        volume_id,
        sets,
        promoted,
    })
}

/// Whether the tape's `unit` version is to be recorded under the catalog's
/// version of that number (r33, the CTO's ruling of 2026-12-22). A version
/// new to the catalog is; one the catalog holds is when [`judge_version`]
/// finds it the same, or cannot tell and the catalog already holds this
/// tape's staging of it ([`matching_stage_set`]), or another staging of it
/// this tape holds: one catalog wrote the tape, so the blocks of one version
/// are of one content. Otherwise it is marked
/// ([`mark_version`]) and reported, and [`TapesVersion::Refused`] says to
/// record nothing of it. A staging an earlier build already attached whose
/// content differs is marked and reported `merged`, and stays as it is:
/// [`TapesVersion::Merged`], no repair.
#[allow(clippy::too_many_arguments)]
fn version_is_the_catalogs(
    tx: &Connection,
    blocks: &[envelope::ManifestUnit],
    unit: &envelope::ManifestUnit,
    unit_id: i64,
    volume_id: i64,
    label: &str,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<TapesVersion> {
    let found = existing_id(
        tx,
        "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = ?2",
        params![unit_id, unit.snapshot_version],
    )?;
    let verdict = match found {
        None => Verdict::Same,
        Some(snapshot_id) => judge_version(tx, unit, snapshot_id, supplement)?,
    };
    let mut attached = false;
    let mut another_attached = false;
    if let Some(snapshot_id) = found {
        let held = |b| -> Result<bool> {
            Ok(matching_stage_set(tx, blocks, b, snapshot_id, volume_id)?.is_some())
        };
        attached = held(unit)?;
        for other in other_stagings(blocks, unit) {
            another_attached |= held(other)?;
        }
    }
    let (word, what) = match (verdict, attached || another_attached) {
        (Verdict::Same, _) => {
            if mark_version(tx, volume_id, label, unit, None)? {
                report
                    .version_conflicts_settled
                    .push(format!("{} v{}", unit.name, unit.snapshot_version));
            }
            return Ok(TapesVersion::Same);
        }
        (Verdict::Unknown(_), true) => return Ok(TapesVersion::NotKnown),
        (Verdict::Differ(what), true) => ("merged", what),
        (Verdict::Differ(what), false) => ("differ", what),
        (Verdict::Unknown(why), false) => ("unknown", why),
    };
    let holders: String = tx.query_row(
        "SELECT COALESCE(group_concat(DISTINCT v.label), '') FROM writes w
           JOIN volumes v ON v.id = w.volume_id
          WHERE w.snapshot_id = ?1 AND w.volume_id <> ?2",
        params![found, volume_id],
        |r| r.get(0),
    )?;
    let details = format!(
        "{what}; the catalog's v{} is recorded on {}",
        unit.snapshot_version,
        if holders.is_empty() {
            "no other volume"
        } else {
            holders.as_str()
        }
    );
    mark_version(tx, volume_id, label, unit, Some((word, &details)))?;
    let conflict = VersionConflict {
        volume: label.to_string(),
        unit: unit.name.clone(),
        unit_uuid: unit.uuid.clone(),
        version: unit.snapshot_version,
        verdict: word.to_string(),
        details,
    };
    // One for the version, however many stagings of it the tape holds.
    if !report.version_conflicts.contains(&conflict) {
        report.version_conflicts.push(conflict);
    }
    Ok(if attached {
        TapesVersion::Merged
    } else {
        TapesVersion::Refused
    })
}

/// What [`version_is_the_catalogs`] settled of a tape's version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapesVersion {
    /// New to the catalog, or the catalog's own by its content: the tape may
    /// also give what the catalog does not have of the version itself.
    Same,
    /// The catalog holds this tape's staging of it, but its content is not
    /// known to be the version's: the tape's rows are recorded, and its list
    /// where the catalog has none, and nothing else it says of the version.
    NotKnown,
    /// The catalog holds this tape's staging of it, and its content is known
    /// not to be the version's: the tape's rows are recorded, and nothing it
    /// says of the version is.
    Merged,
    /// Another version: nothing of it is recorded.
    Refused,
}

/// What [`insert_all`] settled: the volume's row and, for each manifest unit,
/// the stage set it landed on.
struct Inserted {
    volume_id: i64,
    sets: Vec<RebuiltSet>,
    /// Found snapshots item 128's rule made `current` (#478).
    promoted: Vec<Promotion>,
}

/// A stage set of the volume being rebuilt, with what names its catalogue
/// among the operator envelope's `catalogs/` members.
struct RebuiltSet {
    stage_set_id: i64,
    unit_name: String,
    /// The manifest's unit uuid — the one the writing catalogue named the
    /// catalogue file by (`<uuid8>_v<version>`). The catalog's unit has the
    /// same one: a unit is found by its uuid alone (#527).
    unit_uuid: String,
    version: i64,
    /// This tape holds the staging in part: a `range`, or a block that gives
    /// some slice no position (#478, item 130). Only these sets have a
    /// to-do list of slices on other tapes ([`span_to_do`]).
    in_part: bool,
    /// N: the slices the block lists.
    num_slices: i64,
    /// The slice numbers this tape holds, on a tape whose seal was read: the
    /// ones its rows record `written`.
    held_here: Vec<i64>,
}

fn existing_id(tx: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Option<i64>> {
    Ok(tx.query_row(sql, p, |r| r.get::<_, i64>(0)).optional()?)
}

fn ensure_tenant(tx: &Connection, name: &str, report: &mut RebuildReport) -> Result<i64> {
    if let Some(id) = existing_id(tx, "SELECT id FROM tenants WHERE name = ?1", params![name])? {
        return Ok(id);
    }
    // A tenant row carries no key material — `public_key` lives on
    // `encryption_keys`, and `restore` loads identities from `keys/` on
    // disk, never from the DB. So a rebuilt tenant is structurally complete,
    // not a stub with a hole in it; what it lacks is key ROWS, which is the
    // truth (the tape records no recipient list — see #137).
    tx.execute(
        "INSERT INTO tenants (name, notes) VALUES (?1, ?2)",
        params![
            name,
            "rebuilt from a volume's envelope by `catalog rebuild` — no encryption_keys \
             rows were reconstructed, because no tape records a recipient list"
        ],
    )?;
    report.tenants += 1;
    Ok(tx.last_insert_rowid())
}

/// What the catalog holds of a tape's unit.
enum UnitMatch {
    /// The unit itself, found by its uuid.
    Uuid(i64),
    /// No unit of its uuid, but a unit of ANOTHER uuid has its name: two
    /// units of one name (ADR-0012 item 249, #527).
    NameOfAnother { catalog_uuid: String },
    /// Neither: the unit is new to this catalog.
    None,
}

/// Find a unit the catalog already has.
///
/// By uuid: the uuid is the unit's identity, and the name can legitimately
/// have been changed by `unit rename` since the tape was written. A unit of
/// another uuid that has the name is reported, never matched (ADR-0012 item
/// 249, #527). Matching it, as a fallback once did, made two units one: the
/// tape's version was filed under the catalog's unit of that name, its write
/// counted as a copy of that unit, and their file lists merged. Inserting it
/// would hit `UNIQUE(name)` and abort the whole rebuild, so the caller
/// refuses that one unit instead.
fn existing_unit(tx: &Connection, unit: &envelope::ManifestUnit) -> Result<UnitMatch> {
    if let Some(id) = existing_id(
        tx,
        "SELECT id FROM units WHERE uuid = ?1",
        params![unit.uuid],
    )? {
        return Ok(UnitMatch::Uuid(id));
    }
    let by_name: Option<String> = tx
        .query_row(
            "SELECT uuid FROM units WHERE name = ?1",
            params![unit.name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match by_name {
        Some(catalog_uuid) => UnitMatch::NameOfAnother { catalog_uuid },
        None => UnitMatch::None,
    })
}

fn insert_unit(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    tenant_id: i64,
    report: &mut RebuildReport,
) -> Result<i64> {
    // `current_path` stays NULL: the tape says where the data CAME from, not
    // where it lives now, and a rebuilt unit pointing at a path that may no
    // longer exist would invite `snapshot create` to archive the wrong thing.
    //
    // Status is `active`, NOT `tape_only`, for two independent reasons.
    //
    // On the merits: `tape_only` is a POLICY state that `unit mark-tape-only`
    // sets deliberately after checking enforced preconditions (min_copies,
    // min_locations) and it asserts "the source is deleted, the tape is all
    // there is". A rebuild knows nothing of the sort — it has read a tape,
    // not looked at anyone's disk.
    //
    // And in effect: `audit` scopes its per-unit checks to `status = 'active'`
    // (`cli::audit`'s `list_units(conn, None, Some("active"))`). A rebuilt
    // unit marked `tape_only` is invisible to every one of them, so a catalog
    // rebuilt after a disaster reported ZERO violations where the catalog it
    // replaced reported three `copy_count` violations for the same units on
    // the same single tape. Under-reporting risk to an operator who has just
    // lost their database is the worst possible direction for this to fail
    // in — the #105 lesson, in a new place: a silent downgrade is strictly
    // worse than a known violation, because the tool cannot tell.
    tx.execute(
        "INSERT INTO units (uuid, name, tenant_id, status) VALUES (?1, ?2, ?3, 'active')",
        params![unit.uuid, unit.name, tenant_id],
    )?;
    report.units += 1;
    Ok(tx.last_insert_rowid())
}

/// The snapshot row of `unit`'s version, and whether this run inserted it.
fn ensure_snapshot(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    unit_id: i64,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<(i64, bool)> {
    if let Some(id) = existing_id(
        tx,
        "SELECT id FROM snapshots WHERE unit_id = ?1 AND version = ?2",
        params![unit_id, unit.snapshot_version],
    )? {
        return Ok((id, false));
    }
    let facts = supplement
        .snapshots
        .get(&(unit.uuid.clone(), unit.snapshot_version));
    // `source_path` is NOT NULL and is only in `catalog.db`. A version the
    // manifest names and `catalog.db` has no row for has it genuinely
    // unknown, and an invented path would be a lie a later `snapshot create`
    // could act on — so say so in the column.
    let source_path = facts.map(|f| f.source_path.clone()).unwrap_or_else(|| {
        "(unknown: this tape's catalog.db has no row for this version)".to_string()
    });
    let snapshot_type = facts
        .map(|f| f.snapshot_type.clone())
        .unwrap_or_else(|| "full".to_string());
    // Every version is inserted `staged`, as the writing catalog holds it
    // before its tapes seal, and [`promote_spanning_version`] makes it
    // `current` once every slice of one of its stage sets is on a volume
    // this catalog records `sealed` (ADR-0012 items 128, 144 and 288:
    // `layout-session.md` "Promotion and the retire floor"; #595 5-4). The
    // write path's own seal promotes each written snapshot to `current` and
    // never demotes its predecessor, so several `current` versions per unit
    // is the normal shape of this catalog, not an anomaly a rebuild
    // introduces. A tape with no seal it read, or one under a found
    // `initialized` row, leaves its versions `staged` until a sealed volume
    // holds them.
    let status = "staged";
    tx.execute(
        "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path,
                                total_size, file_count)
         VALUES (?1, ?2, ?3, ?7, ?4, ?5, ?6)",
        params![
            unit_id,
            unit.snapshot_version,
            snapshot_type,
            source_path,
            facts.and_then(|f| f.total_size),
            facts.and_then(|f| f.file_count),
            status,
        ],
    )?;
    report.snapshots += 1;
    Ok((tx.last_insert_rowid(), true))
}

/// What the tape says of the version itself (2.5.0): when it was taken, and
/// all that its snapshot left out. Recorded on a row this run inserted, and
/// filled in on a row an earlier rebuild made from a tape that did not say.
/// A tape that says nothing leaves the row "not recorded", never dated by the
/// rebuild; a value the catalog has is never changed; and a version this
/// catalog snapshotted itself is dated by its own row
/// ([`crate::db::version_dates::taken_at_sql`]), so another catalog's tape
/// adds nothing to it. The caller asks only for a version whose content is
/// the tape's.
fn ensure_version_facts(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    inserted: bool,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<()> {
    let facts = supplement
        .snapshots
        .get(&(unit.uuid.clone(), unit.snapshot_version));
    let on_tape = facts.and_then(|f| f.taken_at.clone()).or_else(|| {
        unit.recorded
            .snapshot_taken_at
            .as_deref()
            .and_then(format::catalog_timestamp)
    });
    let (dated, whole, has_rows): (Option<String>, bool, bool) = tx.query_row(
        &format!(
            "SELECT {}, s.left_out_recorded = 1,
                    EXISTS (SELECT 1 FROM snapshot_left_out l WHERE l.snapshot_id = s.id)
               FROM snapshots s WHERE s.id = ?1",
            crate::db::version_dates::taken_at_sql("s")
        ),
        params![snapshot_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // A row just inserted has no stage set yet and would read as this
    // catalog's own snapshot.
    let dated = if inserted { None } else { dated };
    let mut filled = false;
    if let (None, Some(taken_at)) = (&dated, &on_tape) {
        tx.execute(
            "UPDATE snapshots SET taken_at = ?2 WHERE id = ?1 AND taken_at IS NULL",
            params![snapshot_id, taken_at],
        )?;
        filled = true;
    }
    // The list goes with the day: the tape's is this version's only when
    // both are of one snapshot. A row that already has some rows (a snapshot
    // of before 2.5.0) keeps them.
    let one_snapshot = dated.is_none() || dated == on_tape;
    if let (Some((db, _)), Some(f)) = (supplement.db.as_ref(), facts) {
        if f.left_out_recorded && one_snapshot && !whole && !has_rows {
            let rows = ontape_catalog::left_out(db, f.ontape_id)?;
            crate::db::snapshot_left_out::insert(tx, snapshot_id, &rows)?;
            tx.execute(
                "UPDATE snapshots SET left_out_recorded = 1 WHERE id = ?1",
                params![snapshot_id],
            )?;
            filled = true;
        }
    }
    if filled && !inserted {
        report
            .facts_filled
            .push(format!("{} v{}", unit.name, unit.snapshot_version));
    }
    Ok(())
}

/// What the tape says of a staging the catalog already holds as a rebuild
/// made it (2.5.0): when, by which tapectl and how it was made, and the keys
/// proved to open it. Each only where the catalog has none, but for one
/// value that is none: a `staged_at` with no `tapectl_version` beside it is
/// the day a tapectl before 2.5.0 rebuilt the row
/// ([`crate::db::version_dates::staged_at_sql`]), and the tape's own takes
/// its place. The staging is the tape's by its ciphertext, whatever the
/// version's content is judged.
fn fill_staging_facts(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    stage_set_id: i64,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<()> {
    let tape = StagingFacts::of(unit, supplement);
    if tape == StagingFacts::default() {
        return Ok(());
    }
    let now: Option<(StagingFacts, String)> = tx
        .query_row(
            &format!(
                "SELECT {}, tapectl_version, tar_command, decrypt_proof, origin
                   FROM stage_sets ss WHERE id = ?1",
                crate::db::version_dates::staged_at_sql("ss")
            ),
            params![stage_set_id],
            |r| {
                Ok((
                    StagingFacts {
                        staged_at: r.get(0)?,
                        tapectl_version: r.get(1)?,
                        tar_command: r.get(2)?,
                        decrypt_proof: r.get(3)?,
                    },
                    r.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((now, origin)) = now else {
        return Ok(());
    };
    // A staging this catalog made is its own record.
    if origin != "rebuilt" {
        return Ok(());
    }
    let whole = StagingFacts {
        staged_at: now.staged_at.clone().or(tape.staged_at),
        tapectl_version: now.tapectl_version.clone().or(tape.tapectl_version),
        tar_command: now.tar_command.clone().or(tape.tar_command),
        decrypt_proof: now.decrypt_proof.clone().or(tape.decrypt_proof),
    };
    if whole == now {
        return Ok(());
    }
    tx.execute(
        "UPDATE stage_sets SET staged_at = ?2, tapectl_version = ?3, tar_command = ?4,
                               decrypt_proof = ?5
          WHERE id = ?1",
        params![
            stage_set_id,
            whole.staged_at,
            whole.tapectl_version,
            whole.tar_command,
            whole.decrypt_proof,
        ],
    )?;
    report.facts_filled.push(format!(
        "the staging of {} v{}",
        unit.name, unit.snapshot_version
    ));
    Ok(())
}

/// What a tape says of how one of its stagings was made (2.5.0); each `None`
/// is "this tape does not say".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StagingFacts {
    staged_at: Option<String>,
    tapectl_version: Option<String>,
    tar_command: Option<String>,
    decrypt_proof: Option<String>,
}

impl StagingFacts {
    /// From the staging's row in `catalog.db`; the manifest block states the
    /// tapectl alone, and gives it where that row does not.
    fn of(unit: &envelope::ManifestUnit, supplement: &Supplement) -> Self {
        let row = supplement
            .staging
            .get(&(unit.uuid.clone(), unit.stage_set_id));
        StagingFacts {
            staged_at: row.and_then(|r| r.staged_at.clone()),
            tapectl_version: row
                .and_then(|r| r.tapectl_version.clone())
                .or_else(|| unit.recorded.staged_by_tapectl.clone()),
            tar_command: row.and_then(|r| r.tar_command.clone()),
            decrypt_proof: row.and_then(|r| r.decrypt_proof.clone()),
        }
    }
}

/// Item 128's promotion, for a rebuild (`layout-session.md` "Promotion and
/// the retire floor"; ADR-0012 item 130, X24): a spanning version becomes
/// `current` once every slice of one of its stage sets is on a sealed
/// volume ([`crate::policy::coverage::every_slice_on_sealed_volume_sql`]).
///
/// Only volumes the catalog records `sealed` count. "The volume being
/// sealed counted" is confirm's and the adoption's, which seal it in the
/// same transaction; a rebuild never changes a volume's status, so its tape
/// counts only when this run inserted its row `sealed` (a fresh rebuild of a
/// sealed tape). A tape under a found `initialized` row (#360's lost write)
/// does not: its version stays `staged` until the adoption seals the volume
/// and promotes it. A spannable set held whole on a sealed volume meets the
/// rule, every slice being on it.
///
/// Asked of a snapshot this run inserted (`staged`) and of one it found,
/// which an earlier rebuild of another tape of the span left `staged`: the
/// rebuild of the span's last tape, in whichever order the tapes come,
/// promotes it, as the confirm of the last tape to seal did. Guarded as
/// confirm's update is: only from `created` or `staged`, and never a
/// demotion. A found row it promotes is reported
/// ([`RebuildReport::versions_promoted`]) and pushed to `promoted`, whose
/// status-change events are logged after the commit, as confirm logs its
/// own. The promotion of a snapshot the rebuild finds is ADR-0012 item 144:
/// upward only, by item 128's rule over volumes the catalog records sealed,
/// never a change to a volume's status.
fn promote_spanning_version(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    stage_set_id: i64,
    inserted: bool,
    report: &mut RebuildReport,
    promoted: &mut Vec<Promotion>,
) -> Result<()> {
    let before: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT s.status, u.name, u.tenant_id
               FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE s.id = ?1",
            params![snapshot_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let changed = tx.execute(
        &format!(
            "UPDATE snapshots SET status = 'current'
              WHERE id = ?1 AND status IN ('created', 'staged') AND {}",
            crate::policy::coverage::every_slice_on_sealed_volume_sql("?2", None)
        ),
        params![snapshot_id, stage_set_id],
    )?;
    if changed > 0 && !inserted {
        report
            .versions_promoted
            .push(format!("{} v{}", unit.name, unit.snapshot_version));
        if let Some((old_status, unit_name, tenant_id)) = before {
            promoted.push(Promotion {
                snapshot_id,
                old_status,
                unit_name,
                tenant_id,
            });
        }
    }
    Ok(())
}

/// A found snapshot [`promote_spanning_version`] made `current`, with what
/// its status-change event records.
struct Promotion {
    snapshot_id: i64,
    old_status: String,
    unit_name: String,
    tenant_id: i64,
}

/// The other blocks of `blocks`, the tape's whole list, that hold a staging
/// of the version `unit` holds one of: a tape written by a compaction can
/// carry a version in two stagings.
fn other_stagings<'a>(
    blocks: &'a [envelope::ManifestUnit],
    unit: &'a envelope::ManifestUnit,
) -> impl Iterator<Item = &'a envelope::ManifestUnit> {
    blocks.iter().filter(move |b| {
        !std::ptr::eq(*b, unit)
            && b.uuid == unit.uuid
            && b.snapshot_version == unit.snapshot_version
    })
}

/// The stage set of `snapshot_id` that holds any of `unit`'s slices, by its
/// number and ciphertext.
fn stage_set_by_ciphertext(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
) -> Result<Option<i64>> {
    let mut slices: Vec<_> = unit.slices.iter().collect();
    slices.sort_by_key(|s| s.number);
    for slice in slices {
        if let Some(id) = existing_id(
            tx,
            "SELECT ss.id FROM stage_sets ss
             JOIN stage_slices sl ON sl.stage_set_id = ss.id
             WHERE ss.snapshot_id = ?1 AND sl.slice_number = ?2 AND sl.sha256_encrypted = ?3
             ORDER BY ss.id LIMIT 1",
            params![snapshot_id, slice.number, slice.sha256_encrypted],
        )? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The stage set of `snapshot_id` the catalog already holds that is the
/// staging `unit` holds, if any. `blocks` is the tape's whole list, `unit`
/// one of it.
fn matching_stage_set(
    tx: &Connection,
    blocks: &[envelope::ManifestUnit],
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    volume_id: i64,
) -> Result<Option<i64>> {
    // The manifest's `stage_set_id` is an id in the DB that WROTE the tape
    // and means nothing here; reusing it would collide with live rows. The
    // snapshot (unit uuid + version) narrows it to one Version, but a
    // Version can have several stage sets (issue #379): re-staged for a
    // later copy, each staging encrypts under fresh age file keys, so two
    // tapes carrying identical content carry different ciphertext. Keyed on
    // the snapshot alone, tape B's positions attached to tape A's slice rows
    // and tape B then read as corrupt against them.
    //
    // So the stage set is matched on evidence, in this order, and then
    // `ensure_slice` compares EVERY slice of it with the tape, refusing on
    // any mismatch, whichever slice it is:
    //
    // 1. The ciphertext: a stage set of this Version holding ANY of this
    //    block's slices (same number, same `sha256_encrypted`). Each staging
    //    encrypts under fresh file keys, so one shared hash proves the same
    //    stage set; a different staging shares none and gets its own.
    // 2. This volume: a stage set of this Version the catalog already
    //    records as written to THIS volume. A volume is written once
    //    (ADR-0003), so its rows are of the blocks on this tape, and the one
    //    that is none of the tape's OTHER blocks by its ciphertext is this
    //    one -- whatever its slice rows now say. A tape can hold a version in
    //    two stagings (one each of two tapes compacted onto it), so a set
    //    written here may be the other block's: which are is read from the
    //    whole list, so neither the blocks' order nor a second run matters.
    //
    // Matching on the first slice alone (as #379 first did) made a slice-1
    // disagreement miss the stage set, mint a sibling of the same Version
    // and record a second write of it to this volume, where a disagreement
    // on any later slice refused. Now the two refuse alike.
    if let Some(id) = stage_set_by_ciphertext(tx, unit, snapshot_id)? {
        return Ok(Some(id));
    }
    let of_other_blocks = other_stagings(blocks, unit)
        .map(|b| stage_set_by_ciphertext(tx, b, snapshot_id))
        .collect::<Result<Vec<_>>>()?;
    let on_this_volume: Vec<i64> = tx
        .prepare(
            "SELECT ss.id FROM stage_sets ss
             JOIN writes w ON w.stage_set_id = ss.id
             WHERE ss.snapshot_id = ?1 AND w.volume_id = ?2
             ORDER BY ss.id",
        )?
        .query_map(params![snapshot_id, volume_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(id) = on_this_volume
        .into_iter()
        .find(|id| !of_other_blocks.contains(&Some(*id)))
    {
        return Ok(Some(id));
    }
    // A unit with no slices carries no ciphertext to tell its stage sets
    // apart, and no slice row a mismatch could corrupt.
    if unit.slices.is_empty() {
        if let Some(id) = existing_id(
            tx,
            "SELECT id FROM stage_sets WHERE snapshot_id = ?1 ORDER BY id LIMIT 1",
            params![snapshot_id],
        )? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn ensure_stage_set(
    tx: &Connection,
    blocks: &[envelope::ManifestUnit],
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    volume_id: i64,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<i64> {
    if let Some(id) = matching_stage_set(tx, blocks, unit, snapshot_id, volume_id)? {
        fill_staging_facts(tx, unit, id, supplement, report)?;
        return Ok(id);
    }
    // The block's own staging (#527, B14): its unit's uuid and the
    // `stage_set_id` it states, never the unit's name.
    let staging = (unit.uuid.clone(), unit.stage_set_id);
    let slice_size = supplement
        .slice_size
        .get(&staging)
        .copied()
        .or_else(|| unit.slices.iter().map(|s| s.size_bytes).max())
        .unwrap_or(0);
    // The escrow receipt rides the tape in `catalog.db` for volumes written
    // after 2026-09-11 (review finding 2); for older tapes it is NULL and
    // `origin = 'rebuilt'` lets `policy::escrow` say "unknown — attest it"
    // rather than "no recorded recipient list" (#137).
    let receipt = supplement.key_fingerprints.get(&staging).cloned();
    if receipt.is_some() {
        report.receipts_from_tape += 1;
    }
    // What the staging itself recorded (item 295): the tar stream's length
    // (a write states it in the file table's header), how each slice was
    // compressed and the writer's tar. The manifest block states the same
    // three, so the one without the other row still gives them.
    let facts = supplement.staging.get(&staging);
    let stream_bytes = facts
        .and_then(|f| f.stream_bytes)
        .or(Some(unit.stream_bytes).filter(|b| *b > 0));
    let compression = facts
        .and_then(|f| f.compression.clone())
        .or_else(|| unit.compression.clone());
    let tar_version = facts
        .and_then(|f| f.tar_version.clone())
        .or_else(|| unit.tar_version.clone());
    // When and how it was made, as the tape says; NULL where it does not,
    // never the day of the rebuild (`created_at` has that).
    let made = StagingFacts::of(unit, supplement);
    tx.execute(
        "INSERT INTO stage_sets (snapshot_id, status, origin, slice_size,
                                 num_slices, total_encrypted_size, notes,
                                 key_fingerprints, stream_bytes, compression, compression_level,
                                 tar_version, staged_at, tapectl_version, tar_command,
                                 decrypt_proof)
         VALUES (?1, 'cleaned', 'rebuilt', ?2, ?3, ?4, ?5, ?6,
                 ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            snapshot_id,
            slice_size,
            unit.slices.len() as i64,
            unit.slices.iter().map(|s| s.encrypted_bytes).sum::<i64>(),
            "rebuilt from the volume's envelope manifest; slices live on tape only",
            receipt,
            stream_bytes,
            compression,
            facts.and_then(|f| f.compression_level),
            tar_version,
            made.staged_at,
            made.tapectl_version,
            made.tar_command,
            made.decrypt_proof,
        ],
    )?;
    report.stage_sets += 1;
    Ok(tx.last_insert_rowid())
}

fn ensure_slice(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    slice: &envelope::ManifestSlice,
    stage_set_id: i64,
    report: &mut RebuildReport,
) -> Result<i64> {
    let existing: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, sha256_encrypted FROM stage_slices
             WHERE stage_set_id = ?1 AND slice_number = ?2",
            params![stage_set_id, slice.number],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, sha256_encrypted)) = existing {
        // Issue #379: a slice row is reused only when it is the SAME
        // ciphertext. A matching number with a different hash means the
        // catalog and this tape disagree about what the stage set holds;
        // attaching the tape's position to the catalog's row would make the
        // tape read as corrupt against it. Refused, and the transaction
        // leaves the catalog as it was.
        if sha256_encrypted != slice.sha256_encrypted {
            return Err(TapectlError::Other(format!(
                "{} version {}, slice {} of stage set {stage_set_id}: the catalog records \
                 ciphertext sha256 {} but this tape carries {} — the catalog's stage set is \
                 not the one on this tape; the rebuild was rolled back",
                unit.name,
                unit.snapshot_version,
                slice.number,
                sha256_encrypted,
                slice.sha256_encrypted
            )));
        }
        return Ok(id);
    }
    // `staging_path` stays NULL: the slice is on tape, not in staging, and a
    // path here would send `stage clean` hunting for a file that never
    // existed on this machine.
    tx.execute(
        "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                   sha256_plain, sha256_encrypted, continues)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            stage_set_id,
            slice.number,
            slice.size_bytes,
            slice.encrypted_bytes,
            slice.sha256_plain,
            slice.sha256_encrypted,
            slice.continues,
        ],
    )?;
    report.slices += 1;
    Ok(tx.last_insert_rowid())
}

/// What a rebuilt `writes` row records of one unit's write on the tape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    /// The tape is sealed and holds the unit whole: `completed`.
    Completed,
    /// The tape is sealed and holds some, not all, of a staging's slices
    /// (ADR-0012 items 130 and 288): `range`, the run from `first_slice` to
    /// `last_slice`. Any staging, including the one the early warning
    /// interrupted.
    Range { first_slice: i64, last_slice: i64 },
    /// The tape is sealed and holds none of the staging's slices, all
    /// planned after its end: no `writes` row (item 288).
    Unwritten,
    /// No seal marker sealed the tape (#458): `aborted`.
    Aborted,
}

/// Whether `slice` is on this tape (`volume-format-v3.md` §5.1 R3, §5.3 R6):
/// it has a `tape_position` (a range's slice planned on another tape has
/// none, ADR-0012 item 125), at or before a short seal's `ended_after`.
fn slice_on_tape(slice: &envelope::ManifestSlice, ended_after: Option<i64>) -> bool {
    slice
        .tape_position
        .is_some_and(|p| ended_after.is_none_or(|k| p <= k))
}

/// The row a sealed tape gives one manifest block (`volume-format-v3.md`
/// §5.3, ADR-0012 item 288; `layout-session.md` "Confirm"): every block is
/// split by its positions and the seal alone.
/// Of the staging's slices, those with a `tape_position` at or before the
/// seal's `ended_after` (every planned position, on a full seal) are on the
/// tape.
///
/// - A tape with no seal it read: `aborted` (#458).
/// - All N: `completed`, a copy of the version (a staging with no slices is
///   whole, as confirm's `span_split` reads one).
/// - Some, not all: `range`, the run from the lowest to the highest of them.
///   A unit the early warning interrupted is this, under item 288.
/// - None: [`Written::Unwritten`], the staging is not on this tape (§5.1);
///   its positions lie after the end.
fn tape_split(unit: &envelope::ManifestUnit, sealed: bool, ended_after: Option<i64>) -> Written {
    if !sealed {
        return Written::Aborted;
    }
    let held: Vec<i64> = unit
        .slices
        .iter()
        .filter(|s| slice_on_tape(s, ended_after))
        .map(|s| s.number)
        .collect();
    if held.len() == unit.slices.len() {
        return Written::Completed;
    }
    match (held.iter().min(), held.iter().max()) {
        (Some(&first_slice), Some(&last_slice)) => Written::Range {
            first_slice,
            last_slice,
        },
        _ => Written::Unwritten,
    }
}

fn ensure_write(
    tx: &Connection,
    stage_set_id: i64,
    snapshot_id: i64,
    volume_id: i64,
    written: Written,
    report: &mut RebuildReport,
) -> Result<i64> {
    if let Some(id) = existing_id(
        tx,
        "SELECT id FROM writes WHERE stage_set_id = ?1 AND volume_id = ?2",
        params![stage_set_id, volume_id],
    )? {
        return Ok(id);
    }
    // `write_verified = 0`: the tape has not been read back and checked.
    // `volume verify` is what sets that, and a rebuild claiming it would
    // make a verified volume indistinguishable from an assumed one.
    //
    // Issue #458: `completed` is what a passing confirm sets after a seal,
    // and the copy counts read it. A tape whose seal marker was not read
    // gets the status of a write that did not finish: `aborted`, with no
    // completion time. `docs/design/layout-session.md`: an aborted session's
    // tape "is not a copy".
    //
    // #478 (item 121): a range is terminal like a completed write and gets
    // its completion time as confirm gives it one. It is not a copy on its
    // own: its slices count one by one (item 127).
    let (status, notes) = write_status(written);
    tx.execute(
        &format!(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, write_verified,
                             completed_at, notes)
         VALUES (?1, ?2, ?3, ?4, 0,
                 CASE WHEN {holds_p4} THEN datetime('now') END, ?5)",
            holds_p4 = crate::policy::coverage::holds_slices_value("?4")
        ),
        params![stage_set_id, snapshot_id, volume_id, status, notes],
    )?;
    report.writes += 1;
    Ok(tx.last_insert_rowid())
}

/// The `writes.status` and notes a rebuild gives a block ([`Written`]).
fn write_status(written: Written) -> (&'static str, &'static str) {
    match written {
        Written::Completed => (
            "completed",
            "rebuilt from the volume itself; never verified by a read-back",
        ),
        Written::Range { .. } => (
            "range",
            "rebuilt from the volume itself; the tape holds a range of this spannable set's \
             slices, not the whole set, so the write is not a copy on its own; never verified \
             by a read-back",
        ),
        Written::Unwritten => {
            unreachable!("a staging the tape holds none of has no write row to insert")
        }
        Written::Aborted => (
            "aborted",
            "rebuilt from the volume itself; the tape carries no valid seal marker, so the \
             write is recorded as aborted and is not a copy",
        ),
    }
}

/// Item 302 (#582): an `aborted` write an earlier rebuild recorded from a seal
/// it could not read becomes what a rebuild that read the seal would have
/// recorded: `completed` or `range`, its completion time and notes. A snapshot
/// that an unsealed reading left `current` but whose only copy is now a range
/// is `staged`, as [`ensure_snapshot`] inserts one.
fn finish_write(tx: &Connection, write_id: i64, snapshot_id: i64, written: Written) -> Result<()> {
    let (status, notes) = write_status(written);
    tx.execute(
        "UPDATE writes SET status = ?2, completed_at = datetime('now'), notes = ?3
         WHERE id = ?1 AND status = 'aborted'",
        params![write_id, status, notes],
    )?;
    if matches!(written, Written::Range { .. }) {
        tx.execute(
            "UPDATE snapshots SET status = 'staged'
             WHERE id = ?1 AND status = 'current'
               AND NOT EXISTS(SELECT 1 FROM writes WHERE snapshot_id = ?1 AND id <> ?2
                              AND status = 'completed')",
            params![snapshot_id, write_id],
        )?;
    }
    Ok(())
}

/// Item 302 (#582): the `aborted` write (and its `pending` positions) an
/// earlier rebuild gave a staging that this tape, read cleanly, holds none of.
fn drop_aborted_write(tx: &Connection, stage_set_id: i64, volume_id: i64) -> Result<()> {
    tx.execute(
        "DELETE FROM write_positions WHERE write_id IN
            (SELECT id FROM writes WHERE stage_set_id = ?1 AND volume_id = ?2
                                     AND status = 'aborted')",
        params![stage_set_id, volume_id],
    )?;
    tx.execute(
        "DELETE FROM writes WHERE stage_set_id = ?1 AND volume_id = ?2 AND status = 'aborted'",
        params![stage_set_id, volume_id],
    )?;
    Ok(())
}

/// `laid_down`: the slice is on the tape — the tape is sealed and, on a
/// short tape (#420), the slice lies at or before `ended_after`.
fn ensure_position(
    tx: &Connection,
    write_id: i64,
    stage_slice_id: i64,
    slice: &envelope::ManifestSlice,
    laid_down: bool,
    promote: bool,
    report: &mut RebuildReport,
) -> Result<()> {
    // A slice this tape does not plan (a range's slice on another tape,
    // ADR-0012 items 125, 130) has no position here, and so no row: the
    // column is NOT NULL, and a rebuild records only what the tape shows.
    let Some(position) = slice.tape_position else {
        return Ok(());
    };
    if existing_id(
        tx,
        "SELECT id FROM write_positions WHERE write_id = ?1 AND stage_slice_id = ?2",
        params![write_id, stage_slice_id],
    )?
    .is_some()
    {
        // Item 302 (#582): a `pending` position an unreadable seal left is
        // `written` once the seal reads and the slice is on the tape.
        if promote && laid_down {
            tx.execute(
                "UPDATE write_positions SET status = 'written', written_at = datetime('now'),
                        sha256_on_volume = ?3
                 WHERE write_id = ?1 AND stage_slice_id = ?2 AND status = 'pending'",
                params![write_id, stage_slice_id, slice.sha256_encrypted],
            )?;
        }
        return Ok(());
    }
    // `position` is the TAPE POSITION, never the slice number: slices begin
    // after the envelopes and the two diverge further on a multi-unit
    // volume. Confusing them yields a restore that reads the wrong files.
    //
    // Issue #458: on a sealed tape every slice the manifest lists is on it
    // (the seal marker's presence means every file before it is present).
    // On an unsealed one the manifest and the front index are the PLAN —
    // envelopes precede the slices — so the position is recorded `pending`,
    // with nothing measured on the volume, not `written`. So is a position
    // after a short seal's `ended_after` (#420, §5.1): not on this tape,
    // `pending` as the session that wrote the tape left it.
    if laid_down {
        tx.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status, written_at,
                                          sha256_on_volume)
             VALUES (?1, ?2, ?3, 'written', datetime('now'), ?4)",
            params![
                write_id,
                stage_slice_id,
                position.to_string(),
                slice.sha256_encrypted,
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
             VALUES (?1, ?2, ?3, 'pending')",
            params![write_id, stage_slice_id, position.to_string()],
        )?;
    }
    report.positions += 1;
    Ok(())
}

/// Put a staging's file table and id map back into the catalog from the
/// operator envelope's `catalog.db` (`volume-format-v3.md` §1.4; ADR-0012
/// items 265 and 276; #557, #564). **That file is the only source**: a
/// tenant envelope's text is for the heir and for a restore given a tenant's
/// key, and a second source would give two answers.
///
/// A stage set the catalog already holds a table for keeps it, as every
/// found row is kept (a rebuild only adds); one tape of a staging's several
/// serves them all, since the table depends on no tape position. A tape whose
/// `catalog.db` has no table for a staging it holds is not refused (a
/// rebuild is a recovery, and the slices and the manifest are worth
/// recording): the staging is named in the report and the next write of it
/// refuses by name (`volume::write::check_file_tables`).
fn ensure_tables(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    stage_set_id: i64,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<()> {
    let named = || format!("{} v{}", unit.name, unit.snapshot_version);
    let held_already = stage_files_db::exists(tx, stage_set_id)?;
    let Some((db, _)) = supplement.db.as_ref() else {
        if !held_already {
            report.sets_without_table.push(named());
        }
        return Ok(());
    };
    // The staging's id in the writing catalog, which the block states and
    // `catalog.db` keys its rows by; checked against the unit's uuid so a
    // block never reads another unit's rows.
    let on_tape = unit.stage_set_id;
    if !supplement
        .staging
        .contains_key(&(unit.uuid.clone(), on_tape))
    {
        if !held_already {
            report.sets_without_table.push(named());
        }
        return Ok(());
    }
    let in_version = |e: TapectlError| {
        TapectlError::Other(format!("{} v{}: {e}", unit.name, unit.snapshot_version))
    };
    let mut restored = false;
    if !held_already && stage_files_db::exists(db, on_tape)? {
        let mut query = ontape_catalog::file_table(db)?;
        stage_files_db::insert(
            tx,
            stage_set_id,
            query.rows(on_tape)?.map(|r| r.map_err(in_version)),
        )?;
        restored = true;
    }
    // The map is the table's companion: restored whenever the catalog lacks
    // one for this staging and the tape has one, so a catalog that kept a
    // table but lost its map is made whole too.
    if !stage_ids_db::exists(tx, stage_set_id)? && stage_ids_db::exists(db, on_tape)? {
        let ids = ontape_catalog::id_map(db, on_tape)?;
        stage_ids_db::insert(tx, stage_set_id, &ids)?;
        restored = true;
    }
    if restored {
        report.tables_restored += 1;
    }
    if !stage_files_db::exists(tx, stage_set_id)? {
        report.sets_without_table.push(named());
    }
    Ok(())
}

fn ensure_files(
    tx: &Connection,
    unit: &envelope::ManifestUnit,
    snapshot_id: i64,
    supplement: &Supplement,
    report: &mut RebuildReport,
) -> Result<()> {
    let (Some((db, spans)), Some(&ontape_snapshot)) = (
        supplement.db.as_ref(),
        supplement
            .file_snapshot
            .get(&(unit.uuid.clone(), unit.snapshot_version)),
    ) else {
        return Ok(());
    };
    // `snapshot purge` took the version's list, and it stays taken.
    let purged: bool = tx.query_row(
        "SELECT status = 'purged' FROM snapshots WHERE id = ?1",
        params![snapshot_id],
        |r| r.get(0),
    )?;
    if purged {
        return Ok(());
    }
    // `db::ontape_catalog` maps every generation's rows into the catalog's
    // own shape (migration 030), refusing, by row, a value it would have to
    // guess at; its `FileSpans::stream` doc lists what it refuses and the
    // one far-off-mtime exception.
    //
    // Generation 3 (tapectl 1.1.0 on) records each entry's kind and link
    // target, so the rebuilt rows keep them. Generations 1 and 2 record
    // only `is_directory` (#381): a symlink or special file on those tapes
    // is rebuilt as regular — the file table still holds its real type.
    //
    // HAZARD for rows rebuilt from such a tape: a rebuilt row says `Regular`
    // for what may be a FIFO, a device or a symlink, so whatever trusts the
    // kind treats it as a file with data. A reader that opens the source
    // path of every non-directory row (`kind <> 0`) to hash it or read it
    // blocks forever on a FIFO with no writer, and fails on a dangling
    // symlink or follows a live one out of the unit — where the walk's own
    // `Special`/`Symlink` kind would have told it to skip the row.
    //
    // Streamed (issue #413): one on-tape row at a time, straight into the
    // bulk insert, never the whole tape's rows in memory.
    let in_version = |e: TapectlError| {
        TapectlError::Other(format!("{} v{}: {e}", unit.name, unit.snapshot_version))
    };
    let written = spans.stream(db, ontape_snapshot, |entries| {
        files_db::insert_version(tx, snapshot_id, entries.map(|e| e.map_err(in_version)))
    })?;
    report.files += written;
    Ok(())
}

/// The action of a rebuild that recorded no row (review 15 Q4, B4b-5,
/// ADR-0012 item 365): its own, so a re-run that attached nothing never
/// moves a lost write's verify anchor (`adopt_lost::recorded_evidence` reads
/// `catalog_rebuild` alone). The ledger still holds the run.
pub const REBUILD_UNCHANGED_EVENT: &str = "catalog_rebuild_unchanged";

/// Provenance as an `events` row, per ADR-0001 — the catalog is a ledger of
/// claims, and this records which claims came from a tape rather than from
/// having done the work. `catalog_rebuild`, or [`REBUILD_UNCHANGED_EVENT`]
/// when the run recorded no row; returns the event's id, whose text the
/// rebuild's second transaction completes.
fn record_event(
    tx: &Connection,
    report: &RebuildReport,
    volume_id: i64,
    device: &str,
) -> Result<i64> {
    crate::db::events::log_event(
        tx,
        "volume",
        volume_id,
        Some(&report.label),
        rebuild_action(report),
        None,
        None,
        None,
        Some(&event_detail(report, device)),
        None,
    )
}

/// The rebuild event's action for what `report` says the run did so far:
/// `catalog_rebuild`, or [`REBUILD_UNCHANGED_EVENT`] when it did nothing.
/// Asked when the event is written and again once attestation has run.
fn rebuild_action(report: &RebuildReport) -> &'static str {
    if report.is_noop() {
        REBUILD_UNCHANGED_EVENT
    } else {
        "catalog_rebuild"
    }
}

/// The `catalog_rebuild` event's text.
fn event_detail(report: &RebuildReport, device: &str) -> String {
    // The cartridge clause (issue #165): names what File 0's identity
    // resolved to, so the events row — a ledger of claims, ADR-0001 — records
    // WHICH cartridge this rebuild bound as plainly as it already records
    // which tenants/units/snapshots it inserted.
    let cartridge_clause = match (&report.cartridge_barcode, &report.unbound_reason) {
        (Some(barcode), _) if report.cartridge_registered => {
            format!("; registered and bound cartridge \"{barcode}\"")
        }
        (Some(barcode), _) if report.cartridge_bound => {
            format!("; bound to cartridge \"{barcode}\"")
        }
        (Some(barcode), _) => format!("; already on cartridge \"{barcode}\" (unchanged)"),
        (None, Some(reason)) => format!("; left unbound ({reason})"),
        (None, None) => String::new(),
    };
    // Issue #235: the units, not just the labels. The events row is a ledger
    // of claims (ADR-0001), and "unit X now has ZERO copies" is the claim a
    // displacement actually makes — an operator reading `report events` after
    // a disaster-recovery run should not have to re-derive it from a label.
    let displaced_clause = if report.displaced.is_empty() {
        String::new()
    } else {
        let each: Vec<String> = report
            .displaced
            .iter()
            .map(|d| {
                let units: Vec<String> = d
                    .units
                    .iter()
                    .map(|u| {
                        if u.other_copies == 0 {
                            format!(
                                "unit \"{}\" [{}] now has ZERO copies",
                                u.unit_name, u.unit_status
                            )
                        } else {
                            format!(
                                "unit \"{}\" [{}]: {} other copy/copies remain",
                                u.unit_name, u.unit_status, u.other_copies
                            )
                        }
                    })
                    .collect();
                if units.is_empty() {
                    d.label.clone()
                } else {
                    format!("{} ({})", d.label, units.join("; "))
                }
            })
            .collect();
        format!("; displaced from that cartridge: {}", each.join(", "))
    };

    // Issue #458: the claim the rows make, in the ledger. A rebuild that
    // asserted `sealed` says it read a seal; one that did not says so.
    let seal_clause = match &report.unsealed_reason {
        // #420: a short seal is a seal; the ledger says where the tape ended
        // and which units it took none of.
        None => match report.ended_after {
            None => String::new(),
            Some(k) => format!(
                "; SEALED SHORT after file {k}{}{}",
                if report.unwritten_units.is_empty() {
                    String::new()
                } else {
                    format!(
                        ": planned and not written (not a copy here) {}",
                        report.unwritten_units.join(", ")
                    )
                },
                if report.ended_after_recorded {
                    "; ended_after recorded on the existing volume row"
                } else {
                    ""
                }
            ),
        },
        Some(why) if report.seal_read_failed => format!(
            "; SEAL COULD NOT BE READ ({why}): the tape is NOT known to be unsealed — {} — \
             not a copy",
            if report.volume_inserted {
                "recorded as an initialized volume, its writes aborted, quarantined"
            } else {
                "the existing volume row was left alone, the writes this run added are aborted"
            }
        ),
        Some(why) => format!(
            "; NO VALID SEAL MARKER ({why}): {} — not a copy",
            if report.volume_inserted {
                "recorded as an unsealed volume, its writes aborted"
            } else {
                "the existing volume row was left alone, the writes this run added are aborted"
            }
        ),
    };
    // #478 (ADR-0012 items 121, 128 and 130): what the tape holds of each
    // spannable set, when it holds one. Absent for every other tape, whose
    // ledger line is what it was before 1.7.0.
    let mut span_clause = String::new();
    if !report.range_units.is_empty() {
        let ranges: Vec<String> = report.range_units.iter().map(|r| r.describe()).collect();
        span_clause.push_str(&format!(
            "; held as a range (not a copy on its own): {}",
            ranges.join(", ")
        ));
    }
    if !report.versions_promoted.is_empty() {
        span_clause.push_str(&format!(
            "; made current, every slice now on a sealed volume (ADR-0012 item 144): {}",
            report.versions_promoted.join(", ")
        ));
    }
    if !report.facts_filled.is_empty() {
        span_clause.push_str(&format!(
            "; filled in what this tape records and the catalog did not: {}",
            report.facts_filled.join(", ")
        ));
    }
    if !report.spans_in_progress.is_empty() {
        let spans: Vec<String> = report
            .spans_in_progress
            .iter()
            .map(|s| format!("{} v{} ({})", s.unit, s.version, s.describe_missing()))
            .collect();
        span_clause.push_str(&format!(
            "; spanning, staged until its other slices are rebuilt: {}",
            spans.join(", ")
        ));
    }
    let unreadable_clause = if report.unreadable_tenant_envelopes.is_empty() {
        String::new()
    } else {
        format!(
            "; {} tenant envelope(s) unreadable in every copy, rebuilt without them from the \
             operator envelope's catalog.db: {}",
            report.unreadable_tenant_envelopes.len(),
            report.unreadable_tenant_envelopes.join(" | ")
        )
    };
    // #527 (ADR-0012 item 249): the units refused as other units of a name
    // the catalog already gives, with both uuids.
    let refused_clause = if report.refused_units.is_empty() {
        String::new()
    } else {
        let each: Vec<String> = report
            .refused_units
            .iter()
            .map(|r| {
                format!(
                    "{} v{} (tape uuid {}, catalog uuid {})",
                    r.unit, r.version, r.tape_uuid, r.catalog_uuid
                )
            })
            .collect();
        format!(
            "; REFUSED, another unit of a name the catalog already gives (nothing recorded, \
             not a copy): {}",
            each.join(", ")
        )
    };
    // Review 15 Q12 (SC2-1): the units whose catalog name or owner this
    // tape disagrees with, kept as the catalog has them.
    let refused_clause = if report.units_disagreeing.is_empty() {
        refused_clause
    } else {
        let each: Vec<String> = report
            .units_disagreeing
            .iter()
            .map(|d| d.describe())
            .collect();
        format!(
            "{refused_clause}; DISAGREES with the catalog, which was left as it is: {}",
            each.join(" | ")
        )
    };
    let detail = format!(
        "catalog rebuild from volume {} (uuid {}) on {}: {} envelope(s) opened; \
         inserted {} tenant(s), {} unit(s), {} snapshot(s), {} stage set(s), {} slice(s), \
         {} write(s), {} position(s), {} file row(s); {} escrow receipt(s) from tape, {} attested; catalog.db {}{seal_clause}{refused_clause}{span_clause}{unreadable_clause}{cartridge_clause}{displaced_clause}",
        report.label,
        report.uuid,
        device,
        report.envelopes_opened,
        report.tenants,
        report.units,
        report.snapshots,
        report.stage_sets,
        report.slices,
        report.writes,
        report.positions,
        report.files,
        report.receipts_from_tape,
        report.attested,
        // A tape without one is refused before anything is recorded.
        "present",
    );
    detail
}

// ── Cartridge identity (issue #165) ──────────────────────────────────────
//
// Everything below reconstructs the one thing `insert_all` never touched:
// which physical cartridge this tape is on. ADR-0012's ruling: "`catalog
// rebuild --from-volume` binds the cartridge it observed (from File 0's
// identity)". Deliberately its own resolution, not `binding::lookup_cartridge`
// or `binding::resolve_or_register_cartridge`: rebuild has no `--cartridge`
// to prefer or fall back from, and exactly ONE identity claim — read off the
// tape itself, tagged `mam` or `operator` by File 0's own
// `cartridge_identity_source` (issue #192). It shares
// `binding::mount_and_record` for everything after a row is settled on:
// displacement, the `cartridge_volumes` mount, ADR-0011 location
// inheritance, and the `in_use` transition are the one implementation
// ADR-0010 already established, and rebuild does not get a second copy.

/// What File 0's `[media]` table lets a rebuild claim about the cartridge —
/// classified once so every branch below reasons about ONE of three shapes
/// rather than re-deriving it from `Option<format::IdThunkMedia>` each time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RebuildIdentity {
    /// A chip-reported serial. Proves which physical cartridge this is —
    /// established at WRITE time by a real MAM read (migration 014's
    /// write-once rule), so a rebuild trusts it without needing its own live
    /// drive access (ADR-0010's DR leniency: keys and no `drive add`).
    Mam(String),
    /// An operator-typed barcode. Corroborated through the catalog binding,
    /// never string-matched against it (ADR-0012) — `cartridge relabel` is
    /// legitimate and must not break this.
    Operator(String),
    /// No identity this rebuild can safely assume, with the reason so the
    /// operator-facing warning can say which. Never treated as `Mam`:
    /// `docs/design/volume-format-v3.md` §1.1 forbids defaulting an absent
    /// `cartridge_identity_source` to `"mam"`.
    Unknown(String),
}

/// Classify File 0's `[media]` claim. A File 0 with no `[media]` table, or
/// one that does not parse, never reaches here: `rebuild_from_store` refuses
/// it first.
fn classify_media(media: &format::IdThunkMedia) -> RebuildIdentity {
    if media.cartridge_serial.is_empty() {
        return RebuildIdentity::Unknown(
            "this tape's File 0 [media] table records no cartridge identity \
             (cartridge_serial is empty)"
                .to_string(),
        );
    }
    match media.cartridge_identity_source.as_deref() {
        Some("mam") => RebuildIdentity::Mam(media.cartridge_serial.clone()),
        Some("operator") => RebuildIdentity::Operator(media.cartridge_serial.clone()),
        _ => RebuildIdentity::Unknown(format!(
            "this tape's File 0 records cartridge_serial \"{}\" but no \
             cartridge_identity_source (the volume's binding recorded none) — it cannot be told \
             apart from an operator-typed barcode, so it is not assumed to be a \
             chip-verified serial",
            media.cartridge_serial
        )),
    }
}

/// A resolved (found, or freshly registered) cartridge row, ready for
/// [`crate::volume::binding::mount_and_record`].
struct ResolvedCartridge {
    id: i64,
    barcode: String,
    prior_status: String,
    /// A serial match PROVES this is the right physical cartridge.
    ///
    /// True for a `mam` identity resolved by a `serial_number` the catalog
    /// ALREADY held (the row was found BY that serial, which was itself
    /// corroborated against any live drive read before the transaction
    /// opened) or freshly registered, and for an `operator` identity a live
    /// serial match SUPERSEDED.
    ///
    /// False for an `operator` identity resolved by barcode alone with no
    /// live serial to corroborate it against — and, since issue #214, for a
    /// `mam` identity resolved by the operator's unconfirmed CLAIM
    /// (`operator_serial`): that serial is learned by THIS contact, and a
    /// value written for the first time by the very contact now weighing a
    /// displacement witnesses nothing.
    witnessed: bool,
}

/// Resolve File 0's cartridge claim to a row (auto-registering when nothing
/// matches) and, on success, mount `volume_id` onto it via
/// [`crate::volume::binding::mount_and_record`] — the whole of issue #165
/// items 3 through 5.
///
/// Called inside `rebuild_from_store`'s transaction, after the `volumes`
/// INSERT: a volume that exists but is not bound, or a mount recorded for a
/// volume that was never created, are both worse than either change alone.
///
/// Never reads or writes `volumes.status` (item 5) — every status touched
/// here belongs to some OTHER volume (a displaced one, flipped to `erased`
/// by `mount_and_record`, exactly as `volume init` already does) or to the
/// bound `cartridges` row. The rebuilt volume's own status is #158's, landed
/// separately, and this function does not look at it.
#[allow(clippy::too_many_arguments)]
fn resolve_and_bind_cartridge(
    tx: &Connection,
    volume_id: i64,
    label: &str,
    identity: &RebuildIdentity,
    observed_serial: Option<&str>,
    meta: &format::IdThunkVolumeMeta,
    media: &format::IdThunkMedia,
    report: &mut RebuildReport,
) -> Result<()> {
    let unknown_reason = match identity {
        RebuildIdentity::Unknown(reason) => Some(reason.clone()),
        _ => None,
    };
    if let Some(reason) = unknown_reason {
        // The explicit trap this item calls out: a File 0 with no identity to
        // attest must not fail the rebuild. The volume `insert_all` just wrote stays
        // unbound; warn (via the report — `cli::catalog` prints it) and say
        // why. A later run that observes a real identity binds it, because
        // rebuild "only inserts what is missing" (this module's own "What it
        // deliberately does not do").
        report.unbound_reason = Some(reason);
        return Ok(());
    }

    let resolved = match identity {
        RebuildIdentity::Unknown(_) => unreachable!("handled above"),
        RebuildIdentity::Mam(serial) => {
            resolve_mam_identity(tx, serial, label, meta, media, report)?
        }
        RebuildIdentity::Operator(barcode) => {
            resolve_operator_identity(tx, barcode, observed_serial, meta, media, report)?
        }
    };
    report.cartridge_barcode = Some(resolved.barcode.clone());

    // Idempotence (acceptance: "rebuilding the same volume twice changes
    // nothing the second time") and "never edits a row it finds" in one
    // check: does `volume_id` already carry an open mount?
    let already_mounted: Option<i64> = tx
        .query_row(
            "SELECT cartridge_id FROM cartridge_volumes
             WHERE volume_id = ?1 AND unmounted_at IS NULL",
            params![volume_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(existing) = already_mounted {
        if existing != resolved.id {
            let existing_barcode: String = tx.query_row(
                "SELECT barcode FROM cartridges WHERE id = ?1",
                params![existing],
                |r| r.get(0),
            )?;
            return Err(TapectlError::Other(format!(
                "volume \"{label}\" is already bound to cartridge \"{existing_barcode}\" in \
                 this catalog, but this tape's own identity names cartridge \"{}\". `catalog \
                 rebuild` never edits a row it finds — resolve the mismatch by hand before \
                 re-running.",
                resolved.barcode
            )));
        }
        // Same cartridge: an idempotent re-run. Nothing left to do — and
        // nothing counted as newly written, matching `is_noop()`'s contract.
        return Ok(());
    }

    // The unwitnessed-displacement refusal (item 3), rebuild's own version of
    // `binding::refuse_unwitnessed_displacement` (issue #155's rule): that
    // function assumes a PRE-transaction caller with no self-mount to
    // exclude and its message says "re-run this init" — wrong on both counts
    // here, so this is its own query and its own wording, naming both
    // volumes.
    if !resolved.witnessed {
        let sql = format!(
            "SELECT v.label FROM cartridge_volumes cv
             JOIN volumes v ON v.id = cv.volume_id
             WHERE cv.cartridge_id = ?1 AND cv.unmounted_at IS NULL AND cv.volume_id != ?2
               AND {}",
            crate::policy::coverage::in_service("v")
        );
        let mut stmt = tx.prepare(&sql)?;
        let live: Vec<String> = stmt
            .query_map(params![resolved.id, volume_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        if !live.is_empty() {
            let (is_are, volume_s) = if live.len() == 1 {
                ("is", "volume")
            } else {
                ("are", "volumes")
            };
            let labels = live
                .iter()
                .map(|l| format!("\"{l}\""))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(TapectlError::Other(format!(
                "wrong cartridge: volume \"{label}\"'s tape names cartridge \"{}\" by \
                 barcode, with no chip serial to prove it, but this catalog already binds \
                 \"{}\" to {volume_s} {labels}, which {is_are} still live. Say the bytes are \
                 gone first (`tapectl volume retire <label>` or `tapectl cartridge \
                 mark-erased {}`), or, if the registered row is a DIFFERENT physical \
                 cartridge that merely wears the same sticker, free the barcode with \
                 `tapectl cartridge relabel {} <new-barcode>` so this rebuild can \
                 register the tape's own. `catalog rebuild` has no flag that names a \
                 cartridge, so there is no third route. There is no --force for this — \
                 it is a fact tapectl cannot resolve on its own, not a risk to accept.",
                resolved.barcode, resolved.barcode, resolved.barcode, resolved.barcode
            )));
        }
    }

    let is_retired = resolved.prior_status == "retired_permanent";
    report.cartridge_retired = is_retired;

    // No live `MamInfo` here — rebuild has, at most, a bare medium serial
    // (`loaded_medium_serial`, only when a backend resolved); `default()`
    // means `mount_and_record`'s `total_load_count` COALESCE is a no-op,
    // preserving whatever the row already had rather than asserting a
    // reading nobody took.
    let mam = crate::tape::mam::MamInfo::default();
    let serial_for_mount = match identity {
        RebuildIdentity::Mam(s) => Some(s.as_str()),
        // The binding's `identity_source` must read `"operator"`, matching
        // what File 0 already claims — even when this contact separately
        // learned a serial onto the row. `mount_and_record` decides
        // `identity_source` from this argument alone.
        RebuildIdentity::Operator(_) => None,
        RebuildIdentity::Unknown(_) => unreachable!("handled above"),
    };
    // `update_status = !is_retired` (item 3's `retired_permanent` carve-out):
    // the mount is a physical fact, recorded either way, but no amount of
    // contact makes a medium declared permanently unfit fit again — never
    // call anything resembling `refuse_retired`, and never flip the status
    // back to `in_use` (ADR-0011).
    let outcome = crate::volume::binding::mount_and_record(
        tx,
        volume_id,
        resolved.id,
        &resolved.barcode,
        &resolved.prior_status,
        serial_for_mount,
        &mam,
        "catalog rebuild",
        !is_retired,
    )?;
    report.cartridge_bound = true;
    // Issue #235: the impacts travel with the label. This line used to be
    // `.map(|d| d.label)` — discarding, in the statement that received it,
    // the one fact ADR-0004 Tier 1 requires at an irreversible moment.
    // Rendering goes through the same `binding::render_displacement` that
    // `volume init` uses, so the two paths cannot diverge again.
    let now = chrono::Utc::now().naive_utc();
    report.displaced = outcome
        .displaced
        .iter()
        .map(|d| DisplacedVolume {
            label: d.label.clone(),
            units: d
                .impacts
                .iter()
                .map(|i| DisplacedUnit {
                    unit_name: i.unit_name.clone(),
                    unit_status: i.unit_status.clone(),
                    other_copies: i.other_copies,
                })
                .collect(),
            warning: crate::volume::binding::render_displacement(&resolved.barcode, d, now),
        })
        .collect();
    Ok(())
}

/// The capacity to record on a `cartridges` row this module auto-registers
/// (issue #210): the GENERATION TABLE's native figure for the medium File 0
/// names, never `meta.nominal_capacity_bytes` — that field is whatever
/// `media::resolve_capacity` decided at write time, drive
/// `capacity_override` first (ADR-0010 decision 3, issue #183). A
/// `capacity_override` sits ABOVE the cartridge row in that decision's
/// precedence ladder precisely so it can lie about ONE volume on ONE drive
/// (mhvtl's 2400 MB fiction); writing that resolved figure onto a brand-new
/// row would make the next `volume init` — on any drive, override or none —
/// read the drive's lie back as an operator's declaration. The row
/// describes the plastic — exactly the rule `binding.rs`'s own auto-register
/// arm states and applies for `volume init`; this is that same rule, applied
/// here because `binding.rs` is not the caller on this path.
///
/// `cartridges.nominal_capacity` is `NOT NULL` (`001_initial.sql`), so an
/// unparseable `media_type` cannot fall back to NULL as the issue's own text
/// suggests. In practice this branch is unreachable from any tape tapectl
/// itself wrote: File 0's `media_type` is always `Generation::as_str()`
/// (`write.rs`'s `generate_file0` call), which always round-trips
/// through `Generation::parse`. Only a hand-edited or foreign tape could
/// reach it, and refusing the whole rebuild over one unparseable string
/// would make a worse trade than recording the volume's own resolved figure
/// (the pre-#210 behavior) with a warning — the same "ignore and say so"
/// convention `write.rs`'s own generation resolution already uses for a
/// `media_type` it cannot arbitrate.
fn cartridge_capacity_bytes(meta: &format::IdThunkVolumeMeta) -> i64 {
    match crate::media::Generation::parse(&meta.media_type) {
        Some(g) => g.native_capacity_bytes() as i64,
        None => {
            // Warn and fall back rather than refuse (coordinator ruling,
            // issue #210). `cartridges.nominal_capacity` is INTEGER NOT NULL
            // so there is no "unknown" to record, and the alternatives are
            // worse on the path this runs on: refusing to register would
            // leave the volume UNBOUND, and an unbound rebuilt volume can
            // never be bound by a later run on any drive (issue #216) — a
            // permanent state traded for an advisory figure. The volume's
            // own `capacity_bytes`, which is what actually gates writes, is
            // decided at init and untouched here (ADR-0010 decision 3).
            //
            // Unreachable from any tapectl-written tape: `volume init`
            // always writes `media_type: generation.as_str()`, which always
            // round-trips through `Generation::parse`. Only a hand-edited or
            // foreign File 0 reaches this.
            tracing::warn!(
                media_type = %meta.media_type,
                "rebuild: File 0's media_type is not a recognised LTO generation, so the \
                 new cartridge row records this volume's resolved capacity instead of the \
                 generation-table figure. Correct it with \
                 `tapectl cartridge edit <barcode> --generation <G>`, which \
                 re-defaults the capacity when the stored figure was a table value"
            );
            meta.nominal_capacity_bytes
        }
    }
}

/// The `mam`-identity resolve, in three probes: find by `serial_number`;
/// else find by the operator's unconfirmed CLAIM, `operator_serial` (issue
/// #214); else, if nothing already wears S as a barcode, auto-register
/// with `serial_number = S` — the same convention
/// `binding::resolve_or_register_cartridge`'s auto-register uses, but never
/// calling it directly: that function only ever auto-registers FROM a
/// serial (never a barcode, and rebuild's operator path needs exactly that),
/// so sharing it for one identity and not the other would read as more
/// coupled than two short, obviously-parallel functions actually are.
///
/// The cartridge it registers takes File 0's volume `label` as its barcode,
/// as `volume init` gives a new cartridge (ADR-0012 items 219 and 226):
/// registered with its chip serial as the placeholder, then given its first
/// barcode by `binding::give_first_barcode_because`. When another cartridge
/// already wears that label, it keeps the placeholder and
/// `report.cartridge_label_taken` says so. A row the probes find keeps the
/// barcode it has: a rebuild never overwrites one.
fn resolve_mam_identity(
    tx: &Connection,
    serial: &str,
    label: &str,
    meta: &format::IdThunkVolumeMeta,
    media: &format::IdThunkMedia,
    report: &mut RebuildReport,
) -> Result<ResolvedCartridge> {
    if let Some(row) = crate::volume::binding::select_cartridge(tx, "serial_number", serial)? {
        return Ok(ResolvedCartridge {
            id: row.id,
            barcode: row.barcode,
            prior_status: row.status,
            witnessed: true,
        });
    }

    // The operator's own CLAIM (issue #214), probed between the
    // chip-confirmed hit above and the barcode-collision refusal below.
    //
    // `resolve_mam_identity` was the ONE of `record_medium_serial`'s call
    // paths that could not find a row by operator claim at all:
    // `binding::lookup_cartridge` (issue #197's own work),
    // `binding::corroborate_contact` and `resolve_operator_identity` all
    // promote a claim once they have FOUND the row, while this function
    // consulted `serial_number` and then `barcode` and nothing else. That
    // asymmetry is what made the refusal below a dead end on the one path an
    // heir has — its remediation named a command ADR-0003 structurally
    // refuses on the sealed tape a rebuild is by construction reading. This
    // arm closes it, and is what makes that refusal's new recipe executable.
    //
    // Ordered BEFORE the collision check deliberately, not incidentally: it
    // mirrors `binding.rs`, where the claim lookup in `lookup_cartridge`
    // likewise precedes `bind_cartridge`'s barcode-collision arm. A row that
    // CLAIMS this serial is a positive identification; a row merely wearing
    // it as a sticker is not.
    let claimants = crate::volume::binding::select_cartridges_by_operator_serial(tx, serial)?;
    match claimants.len() {
        // Nothing claims it — fall through to the collision refusal below.
        0 => {}
        1 => {
            let row = claimants
                .into_iter()
                .next()
                .expect("length checked to be exactly one");
            // `record_medium_serial` is the one writer of `serial_number`,
            // and the one place the confirm/contradict rule lives. It cannot
            // contradict here (this row was SELECTed BY a claim equal to
            // `serial`), but it is still the only way this column is written
            // — which is exactly what keeps that rule structural.
            crate::volume::binding::record_medium_serial(tx, row.id, &row.barcode, serial)?;
            report.serial_learned = true;
            return Ok(ResolvedCartridge {
                id: row.id,
                barcode: row.barcode,
                prior_status: row.status,
                // NOT `true`, unlike the `serial_number` arm above. Computed
                // the way `resolve_operator_identity` computes it and for the
                // same stated reason: this serial was recorded for the FIRST
                // TIME by this very contact, and proves nothing about a
                // displacement this same contact is about to consider. The
                // arm above may say `true` because the row was found BY a
                // serial the catalog already held; this row was found by an
                // unconfirmed claim.
                witnessed: false,
            });
        }
        _ => {
            // `operator_serial` carries no UNIQUE index, so two hand-typed
            // claims can name one serial. Same shape `lookup_cartridge`
            // raises — count, barcodes, name one — except that `catalog
            // rebuild` has no flag for naming one, so the way out is to
            // correct the claims instead.
            let barcodes: Vec<&str> = claimants.iter().map(|r| r.barcode.as_str()).collect();
            return Err(TapectlError::Other(format!(
                "this tape's File 0 reports medium serial {serial}, which matches no \
                 registered cartridge's serial_number — and matches the operator-claimed \
                 serial of {} pre-registered cartridges ({}), none of them chip-confirmed \
                 yet. `catalog rebuild` cannot tell which one holds this tape, and has no \
                 flag for being told.\n\
                 \n\
                 Correct the claim on each row that is NOT this cartridge, leaving exactly \
                 one claiming {serial}, then re-run this rebuild:\n    \
                 tapectl cartridge edit <barcode> --serial <that cartridge's own serial>",
                claimants.len(),
                barcodes.join(", ")
            )));
        }
    }

    // Same collision `bind_cartridge`'s own auto-register arm refuses: a row
    // already registered under barcode = S (an operator who hand-registered
    // a cartridge using the serial printed on its shell, before it was ever
    // loaded) and NOT claiming S above. Refuse by name rather than surface
    // the raw UNIQUE constraint failure, or silently adopt a row that might
    // be a different physical cartridge.
    if crate::volume::binding::select_cartridge(tx, "barcode", serial)?.is_some() {
        return Err(TapectlError::Other(format!(
            "this tape's File 0 reports medium serial {serial}, which matches no registered \
             cartridge's serial_number — but a cartridge is already registered under the \
             barcode \"{serial}\". `catalog rebuild` cannot tell whether that is this same \
             physical cartridge, registered by hand before it was ever loaded, or a \
             different one whose sticker happens to read the same. It will not guess.\n\
             \n\
             If it IS this cartridge, record that on the row, then re-run this rebuild:\n    \
             tapectl cartridge edit \"{serial}\" --serial {serial}\n\
             That writes the OPERATOR's claim (`operator_serial`) — the only serial column \
             an operator command may write — and this rebuild then finds the row by that \
             claim and lets the chip's own reading confirm it. Nothing need be written to \
             the tape: it is already sealed, and a fresh-write contact with a sealed tape \
             is refused regardless of --force (ADR-0003).\n\
             \n\
             If it is a DIFFERENT cartridge, give the registered one a barcode of its own:\n    \
             tapectl cartridge relabel {serial} <new-barcode>"
        )));
    }

    let manufacturer = media.cartridge_manufacturer.as_deref();
    let length = media.tape_length_meters;
    // `total_load_count` bound explicitly to `NULL`, not left to the
    // schema's `DEFAULT 0` (issue #184): rebuild has no live load-count
    // reading at all, and the schema default would assert a false "zero
    // loads" rather than "never observed".
    tx.execute(
        "INSERT INTO cartridges
            (barcode, media_type, manufacturer, serial_number, tape_length_meters,
             nominal_capacity, status, total_load_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'in_use', NULL)",
        params![
            serial,
            meta.media_type,
            manufacturer,
            serial,
            length,
            cartridge_capacity_bytes(meta),
        ],
    )?;
    let id = tx.last_insert_rowid();
    crate::db::events::log_created(tx, "cartridge", id, serial, None)?;
    report.cartridge_registered = true;
    // ADR-0012 item 226: File 0's volume label is its first barcode, unless
    // another cartridge already wears it (that one keeps it, and this one
    // keeps its chip serial as the placeholder; the report names the label).
    let label = label.trim();
    let barcode = if label.is_empty() || label == serial {
        serial.to_string()
    } else if crate::volume::binding::select_cartridge(tx, "barcode", label)?.is_some() {
        report.cartridge_label_taken = Some(label.to_string());
        serial.to_string()
    } else {
        let first = crate::volume::binding::FirstBarcode {
            barcode: label.to_string(),
            from_flag: false,
        };
        crate::volume::binding::give_first_barcode_because(
            tx,
            id,
            serial,
            &first,
            "catalog rebuild: File 0's volume label (ADR-0012 item 226)",
        )?;
        first.barcode
    };
    Ok(ResolvedCartridge {
        id,
        barcode,
        prior_status: "in_use".to_string(),
        witnessed: true,
    })
}

/// The `operator`-identity resolve: a serial this contact separately
/// observed (if any) wins over the barcode — exactly the priority
/// `binding::lookup_cartridge` gives `--cartridge` at `volume init`: the
/// serial is read off THIS medium, while the barcode is a sticker File 0
/// recorded at write time and may since have been relabelled (ADR-0012).
fn resolve_operator_identity(
    tx: &Connection,
    barcode: &str,
    observed_serial: Option<&str>,
    meta: &format::IdThunkVolumeMeta,
    media: &format::IdThunkMedia,
    report: &mut RebuildReport,
) -> Result<ResolvedCartridge> {
    if let Some(observed) = observed_serial {
        if let Some(row) = crate::volume::binding::select_cartridge(tx, "serial_number", observed)?
        {
            // ADR-0012: "the loaded tape *is* that other cartridge" — the
            // medium's own serial outranks a sticker File 0 merely recorded.
            if row.barcode != barcode {
                report.cartridge_barcode_superseded = Some(barcode.to_string());
            }
            return Ok(ResolvedCartridge {
                id: row.id,
                barcode: row.barcode,
                prior_status: row.status,
                witnessed: true,
            });
        }
    }

    match crate::volume::binding::select_cartridge(tx, "barcode", barcode)? {
        Some(row) => {
            if let (Some(recorded), Some(observed)) = (&row.serial_number, observed_serial) {
                if recorded != observed {
                    return Err(TapectlError::Other(format!(
                        "wrong cartridge: this tape's File 0 names cartridge \"{barcode}\" by \
                         barcode, but this catalog records \"{barcode}\" as medium serial \
                         {recorded}, and the drive holds {observed}. Another cartridge is \
                         wearing \"{barcode}\"'s sticker. There is no --force for this — it \
                         is a fact tapectl cannot resolve on its own, not a risk to accept. \
                         Find the cartridge whose chip reports {recorded}, and give its row the \
                         sticker it wears now: `tapectl cartridge relabel {barcode} <the \
                         sticker cartridge {recorded} wears now>`; then run the rebuild again."
                    )));
                }
            }
            // Computed from the row as SELECTed, before any learning below —
            // a serial recorded FOR THE FIRST TIME by this very contact
            // proves nothing about a displacement this same contact is about
            // to consider (item 3: "a row whose serial was NULL ... proves
            // nothing about it").
            let witnessed = matches!(
                (&row.serial_number, observed_serial),
                (Some(r), Some(o)) if r == o
            );
            if row.serial_number.is_none() {
                if let Some(observed) = observed_serial {
                    crate::volume::binding::record_medium_serial(
                        tx,
                        row.id,
                        &row.barcode,
                        observed,
                    )?;
                    report.serial_learned = true;
                }
            }
            Ok(ResolvedCartridge {
                id: row.id,
                barcode: row.barcode,
                prior_status: row.status,
                witnessed,
            })
        }
        None => {
            // `total_load_count` explicit `NULL`, same reasoning as
            // `resolve_mam_identity`'s auto-register arm.
            tx.execute(
                "INSERT INTO cartridges
                    (barcode, media_type, manufacturer, serial_number, tape_length_meters,
                     nominal_capacity, status, total_load_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'in_use', NULL)",
                params![
                    barcode,
                    meta.media_type,
                    media.cartridge_manufacturer.as_deref(),
                    observed_serial,
                    media.tape_length_meters,
                    cartridge_capacity_bytes(meta),
                ],
            )?;
            let id = tx.last_insert_rowid();
            crate::db::events::log_created(tx, "cartridge", id, barcode, None)?;
            report.cartridge_registered = true;
            Ok(ResolvedCartridge {
                id,
                barcode: barcode.to_string(),
                prior_status: "in_use".to_string(),
                witnessed: true,
            })
        }
    }
}

/// Whether a manifest block gives some of its staging's slices no
/// `tape_position`: this tape's plan holds only a run of them. Layout 3 has
/// no spanning key (`volume-format-v3.md` §1.9, item 288); a block is
/// split by [`tape_split`], and this only says the staging's other slices
/// are planned on other tapes, for the report's to-do list ([`span_to_do`])
/// and for a version that cannot be `current` until they are written.
fn held_in_part(unit: &envelope::ManifestUnit) -> bool {
    unit.slices.iter().any(|s| s.tape_position.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 107: the tenant-key refusal names the `--key` files that were
    /// given — one in the singular, several in the plural — and keeps the
    /// heir recipe after it; any other error, and a call with no key, is
    /// returned untouched.
    #[test]
    fn the_wrong_key_refusal_names_the_key_files_given() {
        use crate::crypto::keys::KeyFile;
        let dir = tempfile::tempdir().unwrap();
        let mut given = Vec::new();
        for name in ["stranger-a.key", "stranger-b.key"] {
            let path = dir.path().join(name);
            std::fs::write(
                &path,
                format!("{}\n", crate::crypto::keys::generate_keypair().secret_key),
            )
            .unwrap();
            given.push(KeyFile::read(&path).unwrap());
        }
        let refusal = || TapectlError::Other(tenant_key_refusal_message());

        let one = name_keys_given(refusal(), &given[..1]).to_string();
        assert!(one.contains("stranger-a.key"), "{one}");
        assert!(one.contains("cannot open the operator envelope"), "{one}");
        assert!(
            one.contains("neither an operator key nor the escrow key"),
            "{one}"
        );
        assert!(!one.contains("this key"), "{one}");
        assert!(one.contains("RESTORE.sh"), "the heir recipe stays: {one}");

        let two = name_keys_given(refusal(), &given).to_string();
        assert!(
            two.contains("stranger-a.key") && two.contains("stranger-b.key"),
            "{two}"
        );
        assert!(two.contains("none of the key files given"), "{two}");
        assert!(two.contains("RESTORE.sh"), "{two}");

        // Untouched: no key given (the library's own callers), another error.
        assert_eq!(
            name_keys_given(refusal(), &[]).to_string(),
            tenant_key_refusal_message()
        );
        let other = name_keys_given(TapectlError::Other("tape unreadable".into()), &given);
        assert_eq!(other.to_string(), "tape unreadable");
    }

    /// The assumption attestation rests on: age unwraps the file key from
    /// the header alone, so a bounded prefix of a large ciphertext is enough
    /// to tell "this identity is a recipient" from "it is not". If a future
    /// age release read payload before deciding, this is the test that
    /// would say so.
    #[test]
    fn an_age_header_prefix_is_enough_to_test_a_recipient() {
        let right = crate::crypto::keys::generate_keypair();
        let wrong = crate::crypto::keys::generate_keypair();
        let plaintext = vec![7u8; 1024 * 1024];
        let ct = crate::staging::encrypt_data(&plaintext, std::slice::from_ref(&right.public_key))
            .unwrap();
        assert!(ct.len() > 4096);
        let head = ct[..4096].to_vec();

        let right_id: AnyIdentity = right.secret_key.parse().unwrap();
        let wrong_id: AnyIdentity = wrong.secret_key.parse().unwrap();

        let ok = age::Decryptor::new_buffered(Cursor::new(head.clone()))
            .and_then(|d| d.decrypt(std::iter::once(&right_id as &dyn age::Identity)));
        assert!(
            ok.is_ok(),
            "the right identity must unwrap from the header alone"
        );

        let no = age::Decryptor::new_buffered(Cursor::new(head))
            .and_then(|d| d.decrypt(std::iter::once(&wrong_id as &dyn age::Identity)));
        assert!(
            matches!(no, Err(age::DecryptError::NoMatchingKeys)),
            "the wrong identity must be refused at the header: {:?}",
            no.as_ref().err()
        );
    }

    /// A File 0 `[media]` table with nothing for a drill to register from:
    /// no manufacturer, no length.
    fn no_facts_media() -> format::IdThunkMedia {
        format::IdThunkMedia {
            cartridge_serial: "HU1234ABCD".to_string(),
            cartridge_identity_source: Some("mam".to_string()),
            cartridge_manufacturer: None,
            tape_length_meters: None,
        }
    }

    /// The File 0 `[volume]` meta every `resolve_mam_identity` drill below
    /// needs — none of them look at it, but the auto-register arm binds it
    /// into the `cartridges` INSERT, so it has to be real.
    fn mam_drill_meta() -> format::IdThunkVolumeMeta {
        format::IdThunkVolumeMeta {
            media_type: "LTO-6".to_string(),
            nominal_capacity_bytes: 2_500_000_000_000,
            mam_capacity_bytes: 2_500_000_000_000,
        }
    }

    /// Issue #236 finding 1: `attest_escrow` leaves a stage set unattested
    /// on THREE different arms -- a slice this key demonstrably is NOT a
    /// recipient of (`NoMatchingKeys`, the permanent Gap statement), a slice
    /// whose header could not be READ at all (an I/O error -- Unknown, not
    /// Gap: the bytes may be perfectly covered and merely unreadable at this
    /// position), and a slice whose header did not PARSE as age at all (also
    /// Unknown). The pre-fix code counted only `report.attested` and folded
    /// all three failure arms into nothing more specific than "not attested
    /// this run" -- `cli::catalog` then asserted the Gap sentence for all
    /// three. This proves the three counters this fix adds move
    /// independently, one per arm, on one run.
    #[test]
    fn attest_escrow_counts_each_unattested_arm_separately() {
        let conn = crate::db::open_memory().unwrap();
        let escrow = crate::crypto::keys::generate_keypair();
        let other = crate::crypto::keys::generate_keypair();
        let op_id = crate::db::queries::insert_tenant(&conn, "op", None, true).unwrap();
        crate::db::queries::insert_escrow_key(
            &conn,
            op_id,
            "escrow",
            "fp",
            &escrow.public_key,
            None,
        )
        .unwrap();

        let slice_at = |position: i64| envelope::ManifestSlice {
            number: 1,
            tape_position: Some(position),
            size_bytes: 100,
            encrypted_bytes: 200,
            sha256_plain: "a".repeat(64),
            sha256_encrypted: "b".repeat(64),
            continues: false,
        };
        let unit_at = |name: &str, position: i64| envelope::ManifestUnit {
            name: name.to_string(),
            uuid: format!("{name}-uuid"),
            snapshot_version: 1,
            stage_set_id: 0,
            payload: "tar".to_string(),
            stream_bytes: 0,
            file_table: None,
            id_map: None,
            tar_version: None,
            compression: None,
            recorded: Default::default(),
            slices: vec![slice_at(position)],
        };
        let manifest = EnvelopeManifest {
            manifest: envelope::ManifestHeader {
                volume: "TEST-VOL".to_string(),
                tenant: "operator".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            units: vec![
                unit_at("attested-unit", 0),
                unit_at("gap-unit", 1),
                unit_at("garbage-unit", 2),
                unit_at("unreadable-unit", 99), // never written to the store
            ],
        };

        let tx = conn.unchecked_transaction().unwrap();
        let mut report = RebuildReport::default();
        insert_all(
            &tx,
            "TEST-VOL",
            "vol-uuid",
            &mam_drill_meta(),
            &TapeDates::default(),
            &manifest,
            &HashMap::new(),
            "recovered",
            None,
            &Supplement::default(),
            &mut report,
        )
        .unwrap();

        let mut store = crate::store::MemStore::new(512 * 1024);
        // Position 0: encrypted to the escrow recipient -- attests.
        let escrow_ct =
            crate::staging::encrypt_data(b"payload", std::slice::from_ref(&escrow.public_key))
                .unwrap();
        store
            .execute(
                &mut Cursor::new(escrow_ct.clone()),
                escrow_ct.len() as u64,
                false,
            )
            .unwrap();
        // Position 1: a real age header, but for a DIFFERENT recipient --
        // NoMatchingKeys, the permanent Gap arm.
        let other_ct =
            crate::staging::encrypt_data(b"payload", std::slice::from_ref(&other.public_key))
                .unwrap();
        store
            .execute(
                &mut Cursor::new(other_ct.clone()),
                other_ct.len() as u64,
                false,
            )
            .unwrap();
        // Position 2: not an age file at all -- the header fails to parse.
        let garbage = b"not an age file at all".to_vec();
        store
            .execute(
                &mut Cursor::new(garbage.clone()),
                garbage.len() as u64,
                false,
            )
            .unwrap();
        // Position 99 is never written -- `read_file_head` errors outright.

        let escrow_id: AnyIdentity = escrow.secret_key.parse().unwrap();
        attest_escrow(&tx, &mut store, &[escrow_id], &manifest, &mut report).unwrap();

        assert_eq!(report.attested, 1, "the escrow-recipient slice must attest");
        assert_eq!(
            report.escrow_attest_not_recipient, 1,
            "a slice encrypted to someone else is the permanent Gap arm"
        );
        assert_eq!(
            report.escrow_attest_unreadable, 1,
            "a slice this store cannot read at all is Unknown, not Gap"
        );
        assert_eq!(
            report.escrow_attest_unparseable, 1,
            "a slice whose header will not parse is Unknown, not Gap"
        );
    }

    /// The post-disaster shape issue #214 is about, built DIRECTLY rather
    /// than through `volume init`: a fresh catalog in which the heir
    /// hand-registered a cartridge under the serial printed on its shell
    /// (`barcode = S`), nothing has ever chip-confirmed it
    /// (`serial_number IS NULL`), and `operator_serial` carries whatever
    /// claim (if any) has been recorded since.
    ///
    /// Deliberately NOT built by the route the issue's prose sketches
    /// ("hand-register barcode = S, then `volume init` binds it by MAM"):
    /// that sequence is refused EARLIER, by `binding.rs`'s own
    /// barcode-collision check in `bind_cartridge`'s auto-register arm, so a
    /// test following it would never reach `resolve_mam_identity` at all and
    /// would pass against unfixed code.
    fn hand_registered(conn: &Connection, barcode: &str, operator_serial: Option<&str>) -> i64 {
        conn.execute(
            "INSERT INTO cartridges
                (barcode, media_type, nominal_capacity, serial_number, operator_serial, status)
             VALUES (?1, 'LTO-6', 2500000000000, NULL, ?2, 'available')",
            params![barcode, operator_serial],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn chip_serial(conn: &Connection, id: i64) -> Option<String> {
        conn.query_row(
            "SELECT serial_number FROM cartridges WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Issue #214: with NOTHING claiming this serial the refusal stands —
    /// but it must name a command that can actually RUN. `volume init` is
    /// structurally refused on the tape a rebuild is reading (it is sealed
    /// by construction, and `decide_fresh_write_contact` refuses an
    /// `AlreadySealed` contact regardless of `--force`, ADR-0003), so the
    /// substring must not appear.
    /// The tenant-key refusal at `open_all_envelopes` is the HEIR's recipe:
    /// the operator key is gone, and this two-line message is how a tenant
    /// gets their own data back without a catalog. Both lines were wrong
    /// (issue #214's sibling sweep): `restore raw-volume` takes `--to`, not
    /// `--dest`, and `raw.rs` names the dumped file from the zone's own
    /// `type_label`, which is `restore_sh` — so `0002_restore_script.bin`
    /// never existed. A recipe read mid-disaster failed at step one.
    ///
    /// Derived, not transcribed: the filename is built from
    /// `ZoneKind::RestoreSh.type_label()` and the same `{:04}_{}.bin` shape
    /// `raw.rs` uses, so renaming the zone breaks this test rather than
    /// silently re-breaking the heir.
    #[test]
    fn the_tenant_key_refusal_names_the_file_raw_volume_actually_writes() {
        let label = crate::volume::layout_model::ZoneKind::RestoreSh.type_label();
        let expected = format!("{:04}_{}.bin", 2, label);

        let err = super::tenant_key_refusal_message();

        assert!(
            err.contains(&expected),
            "the heir recipe must name the file `restore raw-volume` writes \
             ({expected}), got: {err}"
        );
        assert!(
            !err.contains("0002_restore_script.bin"),
            "the stale filename must not come back: {err}"
        );
        assert!(
            err.contains("--to DIR"),
            "`restore raw-volume` takes --to, not --dest: {err}"
        );
        assert!(
            !err.contains("--dest"),
            "--dest is not a flag on any restore subcommand: {err}"
        );
        // Issue #417: the recipe fetches RESTORE.sh alone, not the whole
        // tape, and names File 1's no-tapectl route.
        assert!(
            err.contains("--only restore_sh"),
            "the recipe must dump only RESTORE.sh: {err}"
        );
        assert!(err.contains("fsf 2"), "File 1's mt/dd route: {err}");
        assert!(
            crate::volume::raw::RAW_TYPES.contains(&label),
            "--only accepts the label the recipe names"
        );
    }

    /// Issue #459 item 1: the recipe's second command restored into the
    /// directory its first had dumped RESTORE.sh into, and RESTORE.sh's
    /// `check_destination` (#405) refuses a `--to` that is not empty before
    /// it reads the tape — so the heir's recipe failed at its second step.
    /// The two commands are parsed out of the message, so rewording it cannot
    /// quietly bring the collision back.
    #[test]
    fn the_tenant_key_recipe_restores_into_a_different_directory_than_it_dumped_into() {
        let msg = super::tenant_key_refusal_message();
        let line = |starts: &str| -> String {
            msg.lines()
                .map(str::trim)
                .find(|l| l.starts_with(starts))
                .unwrap_or_else(|| panic!("no `{starts}` command in: {msg}"))
                .to_string()
        };
        let arg_after = |cmd: &str, flag: &str| -> String {
            let mut words = cmd.split_whitespace();
            words
                .find(|w| *w == flag)
                .unwrap_or_else(|| panic!("{cmd}: no {flag}"));
            words
                .next()
                .unwrap_or_else(|| panic!("{cmd}: {flag} has no value"))
                .to_string()
        };
        let dump = line("tapectl restore raw-volume");
        let restore = line("bash ");
        let dumped_into = arg_after(&dump, "--to");
        let restored_into = arg_after(&restore, "--to");
        assert_ne!(
            dumped_into, restored_into,
            "RESTORE.sh refuses a non-empty --to; the script sits in the dump directory:\n{msg}"
        );
        // The script the second command runs lives in the first's directory,
        // so the destination is not the directory that holds it.
        let script = restore.split_whitespace().nth(1).unwrap();
        let script_dir = std::path::Path::new(script).parent().unwrap();
        assert_eq!(script_dir, std::path::Path::new(&dumped_into));
        assert_ne!(std::path::Path::new(&restored_into), script_dir);
    }

    #[test]
    fn mam_identity_collision_names_cartridge_edit_not_volume_init() {
        let conn = crate::db::open_memory().unwrap();
        hand_registered(&conn, "HU1234ABCD", None);

        let mut report = RebuildReport::default();
        let err = resolve_mam_identity(
            &conn,
            "HU1234ABCD",
            "L6-0001",
            &mam_drill_meta(),
            &no_facts_media(),
            &mut report,
        );
        let err = match err {
            Ok(r) => panic!(
                "expected a refusal, but it resolved to cartridge \"{}\" (id {})",
                r.barcode, r.id
            ),
            Err(e) => e.to_string(),
        };

        assert!(
            err.contains("tapectl cartridge edit"),
            "the refusal must name the command that actually repairs this: {err}"
        );
        assert!(
            !err.contains("volume init"),
            "`volume init` is refused on the sealed tape being rebuilt from (ADR-0003), \
             so naming it leaves the heir with no executable step: {err}"
        );
        assert!(
            err.contains("tapectl cartridge relabel"),
            "the different-cartridge branch must survive: {err}"
        );
    }

    /// Issue #214: once the operator's claim is on the row,
    /// `resolve_mam_identity` finds it and promotes the claim to
    /// chip-confirmed — the arm that makes the refusal above a repairable
    /// state rather than a dead end.
    ///
    /// `witnessed` must be FALSE: the serial was learned by THIS contact, so
    /// it proves nothing about a displacement this same contact is about to
    /// consider (the rule `resolve_operator_identity` already states).
    #[test]
    fn mam_identity_binds_a_row_whose_operator_claim_names_this_serial() {
        let conn = crate::db::open_memory().unwrap();
        let id = hand_registered(&conn, "HU1234ABCD", Some("HU1234ABCD"));

        let mut report = RebuildReport::default();
        let resolved = resolve_mam_identity(
            &conn,
            "HU1234ABCD",
            "L6-0001",
            &mam_drill_meta(),
            &no_facts_media(),
            &mut report,
        )
        .unwrap();

        assert_eq!(resolved.id, id, "it must adopt the hand-registered row");
        assert_eq!(resolved.barcode, "HU1234ABCD");
        assert!(
            !resolved.witnessed,
            "a serial learned by THIS contact witnesses nothing"
        );
        assert!(report.serial_learned, "the promotion must be reported");
        assert!(
            !report.cartridge_registered,
            "it must adopt the existing row, never register a second one"
        );
        assert_eq!(
            chip_serial(&conn, id).as_deref(),
            Some("HU1234ABCD"),
            "the claim must be promoted to the chip-confirmed column"
        );
    }

    /// Issue #214: two rows claiming the same serial is the one case the new
    /// arm must NOT guess at. `catalog rebuild` has no `--cartridge` flag, so
    /// the remediation named has to be one that exists.
    #[test]
    fn mam_identity_refuses_when_two_rows_claim_the_same_serial() {
        let conn = crate::db::open_memory().unwrap();
        hand_registered(&conn, "BC-ONE", Some("HU1234ABCD"));
        hand_registered(&conn, "BC-TWO", Some("HU1234ABCD"));

        let mut report = RebuildReport::default();
        let err = resolve_mam_identity(
            &conn,
            "HU1234ABCD",
            "L6-0001",
            &mam_drill_meta(),
            &no_facts_media(),
            &mut report,
        );
        let err = match err {
            Ok(r) => panic!(
                "expected a refusal, but it resolved to cartridge \"{}\" (id {})",
                r.barcode, r.id
            ),
            Err(e) => e.to_string(),
        };

        assert!(err.contains("BC-ONE") && err.contains("BC-TWO"), "{err}");
        assert!(
            err.contains("tapectl cartridge edit"),
            "the way out has to be a command that exists — `catalog rebuild` has no \
             --cartridge: {err}"
        );
        assert!(
            !err.contains("--cartridge"),
            "`catalog rebuild` has no --cartridge flag: {err}"
        );
        assert!(
            !report.cartridge_registered,
            "an ambiguous claim must never auto-register a third row: {err}"
        );
    }

    /// #420: `catalog rebuild --from-volume` of a tape that ended early,
    /// against the write that made it (`volume::restore::short_tape`).
    mod short_ending {
        use super::*;
        use crate::store::{MemStore, Store};
        use crate::tape::contact::{ContactSite, Medium, Operation};
        use crate::volume::restore::short_tape::{self, ShortTape, LABEL};
        use crate::volume::tape_map::locate_and_judge_seal;

        fn cfg() -> &'static crate::config::Config {
            static CFG: std::sync::OnceLock<crate::config::Config> = std::sync::OnceLock::new();
            CFG.get_or_init(crate::config::Config::default)
        }

        fn rebuild_into(conn: &Connection, t: &mut ShortTape) -> RebuildReport {
            let scratch = tempfile::tempdir().unwrap();
            rebuild_from_store(
                conn,
                &mut t.store,
                std::slice::from_ref(&t.operator),
                Some(LABEL),
                "recovered",
                Some("lto0"),
                scratch.path(),
                "memstore",
                ContactSite::new(
                    cfg(),
                    Operation::CatalogRebuild,
                    "memstore",
                    Medium::NoBackend,
                ),
            )
            .unwrap()
        }

        /// `(unit, writes.status)` and every `(unit, position, status)` of
        /// the volume's writes, in a stable order.
        #[allow(clippy::type_complexity)]
        fn rows_and_positions(
            conn: &Connection,
        ) -> (Vec<(String, String)>, Vec<(String, i64, String)>) {
            let writes = conn
                .prepare(
                    "SELECT u.name, w.status FROM writes w
                       JOIN snapshots s ON s.id = w.snapshot_id
                       JOIN units u ON u.id = s.unit_id
                       JOIN volumes v ON v.id = w.volume_id
                      WHERE v.label = ?1 ORDER BY u.name",
                )
                .unwrap()
                .query_map(params![LABEL], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let positions = conn
                .prepare(
                    "SELECT u.name, CAST(wp.position AS INTEGER), wp.status
                       FROM write_positions wp
                       JOIN writes w ON w.id = wp.write_id
                       JOIN snapshots s ON s.id = w.snapshot_id
                       JOIN units u ON u.id = s.unit_id
                       JOIN volumes v ON v.id = w.volume_id
                      WHERE v.label = ?1 ORDER BY 2",
                )
                .unwrap()
                .query_map(params![LABEL], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (writes, positions)
        }

        fn volume_ending(conn: &Connection) -> (String, Option<i64>, i64) {
            conn.query_row(
                "SELECT status, ended_after, num_data_files FROM volumes WHERE label = ?1",
                params![LABEL],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        }

        /// Issue #650 D5 (ADR-0012 item 345): every contact takes its
        /// "contact-open" and "health-sweep" phases; `catalog rebuild` took
        /// neither.
        #[test]
        fn a_rebuild_takes_its_open_and_sweep_phases() {
            let mut t = short_tape::short_tape();
            let fresh = crate::db::open_memory().unwrap();
            let (_, started) = crate::progress::phases_started_in(|| rebuild_into(&fresh, &mut t));
            let contacts: i64 = fresh
                .query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(contacts, 1, "positive control: one contact");
            let n = |p: &str| started.iter().filter(|s| *s == p).count();
            assert_eq!(
                (n("contact-open"), n("health-sweep")),
                (1, 1),
                "catalog rebuild: {started:?}"
            );
        }

        /// THE pin: a rebuild of a short tape gives the rows the write that
        /// made it gave — each unit `completed`, `range` or no row alike, the
        /// same positions `written` (at or before K) and `pending` (after it),
        /// and the same `ended_after` — so the catalog says the same thing
        /// about the tape whether it wrote it or read it back
        /// (layout-session.md "Later contacts").
        #[test]
        fn a_rebuild_of_a_short_tape_gives_the_rows_the_write_gave() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            let fresh = crate::db::open_memory().unwrap();
            let report = rebuild_into(&fresh, &mut t);

            assert_eq!(report.unsealed_reason, None, "a short seal is a seal");
            assert_eq!(report.ended_after, Some(u64::from(k)));
            // Item 288: the unit the early warning interrupted holds its
            // first slice, so it is a range; only the one after it is
            // planned and not written, and has no row.
            assert_eq!(report.unwritten_units, vec!["charlie v1"]);
            assert_eq!(report.range_units.len(), 1, "{report:?}");
            assert_eq!(
                (
                    report.range_units[0].unit.as_str(),
                    report.range_units[0].first_slice,
                    report.range_units[0].last_slice
                ),
                ("bravo", 1, 1)
            );
            assert!(report.volume_inserted);

            let written = rows_and_positions(&t.conn);
            let rebuilt = rows_and_positions(&fresh);
            assert_eq!(
                rebuilt.0,
                vec![
                    ("alpha".to_string(), "completed".to_string()),
                    ("bravo".to_string(), "range".to_string()),
                ]
            );
            // The write gives every unit the same three-way split (item
            // 288), with no exception: what the rebuild records, the write
            // recorded, every position and its status included.
            assert_eq!(written.0, rebuilt.0, "the rows agree");
            assert_eq!(rebuilt.1, written.1, "the positions agree");
            for (unit, position, status) in &rebuilt.1 {
                let expect = if *position <= i64::from(k) {
                    "written"
                } else {
                    "pending"
                };
                assert_eq!(status, expect, "{unit} at {position}");
            }
            // The volume: sealed, its short ending recorded, and only the
            // slices at or before K counted as its data files.
            let slices_on_tape = t
                .positions
                .iter()
                .flat_map(|(_, p)| p.iter())
                .filter(|p| **p <= k)
                .count() as i64;
            assert_eq!(
                volume_ending(&fresh),
                ("sealed".to_string(), Some(i64::from(k)), slices_on_tape)
            );
            assert_eq!(
                volume_ending(&t.conn).1,
                Some(i64::from(k)),
                "the write recorded the same ending"
            );

            // Nothing about a unit the tape did not take counts as a copy.
            let copies = |unit: &str| -> i64 {
                let id: i64 = fresh
                    .query_row("SELECT id FROM units WHERE name = ?1", [unit], |r| r.get(0))
                    .unwrap();
                crate::cli::audit::copy_count_for_unit(&fresh, id).unwrap()
            };
            assert_eq!(copies("alpha"), 1);
            assert_eq!(copies("bravo"), 0);
            assert_eq!(copies("charlie"), 0);

            // A second run adds nothing.
            let again = rebuild_into(&fresh, &mut t);
            assert!(again.is_noop(), "{again:?}");
            assert_eq!(again.ended_after, Some(u64::from(k)));
        }

        /// The control: the same write sealed full rebuilds as every tape
        /// did before 1.6.0 — no ending recorded, every write completed,
        /// every position written.
        #[test]
        fn a_rebuild_of_a_full_tape_is_unchanged() {
            let mut t = short_tape::full_tape();
            let fresh = crate::db::open_memory().unwrap();
            let report = rebuild_into(&fresh, &mut t);
            assert_eq!(report.unsealed_reason, None);
            assert_eq!(report.ended_after, None);
            assert!(report.unwritten_units.is_empty());
            let (writes, positions) = rows_and_positions(&fresh);
            assert!(writes.iter().all(|(_, s)| s == "completed"), "{writes:?}");
            assert!(
                positions.iter().all(|(_, _, s)| s == "written"),
                "{positions:?}"
            );
            assert_eq!(positions.len(), 6);
            assert_eq!(volume_ending(&fresh), ("sealed".to_string(), None, 6));
            assert_eq!(rows_and_positions(&t.conn), (writes, positions));
        }

        /// Item 347 R3: a front index that parses and is not consistent (an
        /// entry gone, a gap in its positions) is refused by name before
        /// anything is recorded, naming the readers that go by the seal's
        /// copy, as an unreadable one is refused.
        #[test]
        fn a_rebuild_refuses_an_inconsistent_front_index_by_name() {
            let mut t = short_tape::full_tape();
            let first_slice = crate::volume::tape_map::read_front_index(&mut t.store, 3)
                .into_result()
                .unwrap()
                .doc
                .files
                .iter()
                .find(|e| e.type_label == "data_slice")
                .unwrap()
                .position;
            t.store.files[3] =
                crate::volume::tape_map::tests::front_index_without_entry(&mut t, first_slice);
            let fresh = crate::db::open_memory().unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let err = rebuild_from_store(
                &fresh,
                &mut t.store,
                std::slice::from_ref(&t.operator),
                Some(LABEL),
                "recovered",
                Some("lto0"),
                scratch.path(),
                "memstore",
                ContactSite::new(
                    cfg(),
                    Operation::CatalogRebuild,
                    "memstore",
                    Medium::NoBackend,
                ),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("the front index (file 3) is not consistent"),
                "{err}"
            );
            assert!(err.contains("restore raw-volume"), "{err}");
            let volumes: i64 = fresh
                .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(volumes, 0, "nothing recorded");
        }

        /// Backlog P2 (PR #668's preserved latent issues): a File 0 whose
        /// `[layout] front_index` pointer is negative names no tape position,
        /// and the rebuild refuses it by name, as the adoption of a lost write
        /// does, before anything is recorded. It was read `as u32`, so the
        /// pointer wrapped to file 4294967295 and came back a read failure.
        #[test]
        fn a_rebuild_refuses_a_negative_file0_front_index_pointer_by_name() {
            let mut t = short_tape::full_tape();
            t.store.files[0] =
                format::rewrite_file0(&t.store.files[0], "front_index = 3", "front_index = -1");
            let fresh = crate::db::open_memory().unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let err = rebuild_from_store(
                &fresh,
                &mut t.store,
                std::slice::from_ref(&t.operator),
                Some(LABEL),
                "recovered",
                Some("lto0"),
                scratch.path(),
                "memstore",
                ContactSite::new(
                    cfg(),
                    Operation::CatalogRebuild,
                    "memstore",
                    Medium::NoBackend,
                ),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("File 0 names front index position -1"),
                "{err}"
            );
            let volumes: i64 = fresh
                .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(volumes, 0, "nothing recorded");
        }

        /// R3 for attestation: the escrow key is asked of each unit's first
        /// slice header, and on a short tape a unit whose first slice lies
        /// past `ended_after` is not read at all (the MemStore holds nothing
        /// there, so a read would count as unreadable).
        #[test]
        fn attestation_reads_no_slice_past_the_end_of_a_short_tape() {
            let mut t = short_tape::short_tape();
            let fresh = crate::db::open_memory().unwrap();
            rebuild_into(&fresh, &mut t);
            // As for a tape whose catalog.db carried no receipts, with the
            // key in hand registered as the escrow recipient.
            fresh
                .execute("UPDATE stage_sets SET key_fingerprints = NULL", [])
                .unwrap();
            fresh
                .execute(
                    "INSERT INTO tenants (name, is_operator, status) VALUES ('escrowee', 1, 'active')",
                    [],
                )
                .unwrap();
            let public = t.operator.to_public();
            fresh
                .execute(
                    "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key,
                                                  key_type, is_active, is_escrow)
                     VALUES (last_insert_rowid(), 'escrow', ?1, ?1, 'primary', 1, 1)",
                    params![public],
                )
                .unwrap();
            let report = rebuild_into(&fresh, &mut t);
            assert!(report.key_is_escrow);
            assert_eq!(report.escrow_attest_unreadable, 0, "{report:?}");
            assert_eq!(
                report.attested, 2,
                "alpha's and bravo's first slices: {report:?}"
            );
            assert_eq!(
                report.unknown_remaining, 0,
                "a cut set is not counted as unknown"
            );
        }

        /// §1.2 rule 6's acceptance, through [`locate_and_judge_seal`]: on a
        /// Layout 3 tape an early seal that counts the medium is the short
        /// seal, and File 0 needs no `requires` entry for it (D1; the
        /// Layout 2 rule that asked for `short-seal` is gone).
        #[test]
        fn an_early_seal_that_counts_the_medium_is_the_short_seal() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            let file0 = String::from_utf8(
                crate::store::read_small_bytes(&mut t.store, 0, "File 0").unwrap(),
            )
            .unwrap();
            assert!(
                file0.contains("requires = [\"mlkem768x25519\"]"),
                "D1: {file0}"
            );
            let fi_raw = crate::store::read_small_bytes(&mut t.store, 3, "File 3").unwrap();
            let fi = format::without_nul_padding(&fi_raw).to_vec();

            let located = locate_and_judge_seal(&mut t.store, &fi, 3, t.planned_seal);
            assert!(matches!(located.verdict, format::SealVerdict::Sealed(_)));
            assert_eq!(located.ended_after, Some(k));
            assert_eq!(located.position, Some(k + 1));

            // A seal found at the planned position that states another
            // count is the two ends disagreeing, not a full seal.
            let mut store = MemStore::new(short_tape::BS as usize);
            for f in 0..t.planned_seal {
                let bytes = if f <= k + 1 {
                    crate::store::read_small_bytes(&mut t.store, f, "file").unwrap_or_default()
                } else {
                    b"stand-in".to_vec()
                };
                store
                    .execute(
                        &mut std::io::Cursor::new(bytes.clone()),
                        bytes.len() as u64,
                        false,
                    )
                    .unwrap();
            }
            let short_seal = crate::store::read_small_bytes(&mut t.store, k + 1, "seal").unwrap();
            store
                .execute(
                    &mut std::io::Cursor::new(short_seal.clone()),
                    short_seal.len() as u64,
                    false,
                )
                .unwrap();
            let located = locate_and_judge_seal(&mut store, &fi, 3, t.planned_seal);
            let format::SealVerdict::Unsealed(why) = &located.verdict else {
                panic!("a short seal at the planned position is no full seal: {located:?}");
            };
            assert!(why.contains("disagree"), "{why}");
        }
    }
}
