//! `volume verify` and `volume identify`: the keyless chain walk over a
//! sealed volume's own front index, and File 0 read and corroborated against
//! the catalog. Moved unchanged out of `volume/write.rs` (finding A5).

use rusqlite::{params, Connection, OptionalExtension};
use tracing::{info, warn};

use crate::config::Config;
use crate::db::queries;
use crate::error::{Result, TapectlError};
use crate::progress;
use crate::tape::contact::{self, ContactSite, Operation};
use crate::tape::contact_runner::{Ending, OpenContact, ReadCheck, Swept, Timings};

use crate::store::{ConfirmPlan, Store, Tier};

use super::binding;
use super::format;
use super::layout_model::{CapacityBudget, ContentSource, Layout, LayoutEntry, ZoneKind};
use super::loaded;
use super::quarantine::{
    clear_condition_on_clean_full_verify, quarantine_on_medium_evidence, ConditionCleared,
    QuarantineEffect,
};
use super::session;
use super::tape_map;
use super::write::readback_bytes;

/// The log target the moved events keep: they were `volume::write`'s before
/// finding A5 moved them here, and an operator's log filter names that
/// target (the precedent is `tape::contact_runner::sweep`, item 343).
const LOG_TARGET: &str = "tapectl::volume::write";

/// Verify a volume via the v2 keyless chain walk
/// (`docs/design/volume-format-v3.md` §6) — the same algorithm
/// `session::SealedPending::confirm` runs at seal time and `RESTORE.sh
/// --verify` reimplements independently in bash
/// (`docs/design/v2-open-questions.md` §10: "one chain walk, three
/// consumers"; this is consumer 2). `tier` selects `Tier::Integrity`
/// (default, `--full`: hash every content file against the front index's
/// ciphertext hashes) or `Tier::Navigable` (`--quick`: seal binding + front
/// index self-consistency only); the tier actually achieved is recorded
/// honestly in `verification_sessions.verify_type` (`full`/`quick`,
/// ADR-0001).
///
/// There is no in-memory session `Layout` to diff against here — this can
/// run long after (possibly years after) the write session that sealed the
/// volume, and no serialized Layout is persisted anywhere. So the `Layout`
/// `Store::confirm` checks against is reconstructed FROM the just-read front
/// index itself: this makes `chain_walk`'s step-3 "diff against the Layout"
/// a tautology by construction, but the seal-binding hash (step 2) and the
/// per-file content hash (step 4, Integrity tier) still independently verify
/// the tape against itself — exactly what a keyless heir running `RESTORE.sh
/// --verify` can do, and (today) no more: this function has DB access but
/// nothing to cross-check the front index's claims against, since
/// metadata-file sizes/hashes are not recorded anywhere in the DB — only
/// slice cursor rows are (`write_positions.stage_slice_id` is `NOT NULL`).
/// See the T8 report for this as a known, accepted limitation.
/// Record one `verification_results` row per mismatch (issue #142).
///
/// `verification_sessions` has always carried the AGGREGATE — how many
/// slices failed — and `verification_results` has been defined and indexed
/// since `001_initial.sql` with no writer at all. So a failed verify could
/// say "3 failed" and never which three, which is the difference between an
/// operator who knows what to re-copy and one who re-copies a whole tape.
///
/// WHAT CANNOT BE RECORDED, AND WHY THAT IS NOT A BUG HERE.
/// `write_position_id` and `stage_slice_id` are both `NOT NULL REFERENCES`,
/// and only SLICES get a `write_positions` cursor row — `write_positions.
/// stage_slice_id` is `NOT NULL`, so the seal marker, the front index, the
/// envelopes and every other metadata file have nothing to point at. A
/// mismatch at one of those positions therefore has no row it could legally
/// occupy, and this SKIPS it rather than inventing a cursor or relaxing the
/// schema. Nothing is lost: every mismatch, recordable or not, is in
/// `Evidence::mismatches`, which `volume verify --json` now prints in full
/// and `warn!` has always logged, and the session aggregate still counts
/// them all. The return value is how many rows were actually written, so a
/// caller can tell "recorded" from "counted".
///
/// Returns the number of rows inserted.
pub(crate) fn record_verification_results(
    conn: &Connection,
    session_id: i64,
    volume_id: i64,
    evidence: &crate::store::Evidence,
) -> Result<usize> {
    // `write_positions.position` is TEXT (001_initial.sql), holding the
    // decimal position — matched as a string, the way every writer of
    // that column stores it (`position.to_string()`).
    //
    // Review 15 #3 (B1-1): only a position the tape held something at
    // (`written`, or `failed` by a streamed slice's hash). A `pending` row is
    // a slice planned and never written; on a short seal at K+1 it is a set
    // the seal withdrew, whose positions the passing re-confirm deletes,
    // which a result pointing at one would forbid (`verification_results`'
    // foreign key), so the seal could never commit. A seal is no slice: its
    // failure stays in `verification_sessions` and the log.
    let mut cursor = conn.prepare(
        "SELECT wp.id, wp.stage_slice_id
         FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         WHERE w.volume_id = ?1 AND wp.position = ?2 AND wp.status <> 'pending'
         LIMIT 1",
    )?;
    let mut insert = conn.prepare(
        "INSERT INTO verification_results
            (session_id, write_position_id, stage_slice_id, result,
             expected_sha256, actual_sha256, notes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;

    let mut recorded = 0usize;
    for m in &evidence.mismatches {
        let found: Option<(i64, i64)> = cursor
            .query_row(params![volume_id, m.position.to_string()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((write_position_id, stage_slice_id)) = found else {
            continue;
        };
        let hashes = m.kind.compares_hashes();
        insert.execute(params![
            session_id,
            write_position_id,
            stage_slice_id,
            mismatch_result(m.kind),
            hashes.then_some(m.expected.as_str()),
            hashes.then_some(m.actual.as_str()),
            // The true kind always survives here, even where `result` had to
            // round it to one of the schema's five values.
            format!(
                "{}: expected {}, found {}",
                m.kind.label(),
                m.expected,
                m.actual
            ),
        ])?;
        recorded += 1;
    }
    Ok(recorded)
}

/// How many tape files a walk failed (review 15 #44): the distinct positions
/// among its mismatches. A position can carry several (File 3's
/// self-consistency checks all report at File 3), and one file is one
/// failure; the full list stays in `Evidence::mismatches`.
pub(crate) fn failed_files(evidence: &crate::store::Evidence) -> usize {
    let mut positions: Vec<u32> = evidence.mismatches.iter().map(|m| m.position).collect();
    positions.sort_unstable();
    positions.dedup();
    positions.len()
}

/// Why a verify cannot make its Layout of volume `label`'s front index:
/// File 3 read and does not parse (`e`, the parser's error).
fn front_index_unparseable(label: &str, e: &TapectlError) -> TapectlError {
    TapectlError::Other(format!(
        "volume \"{label}\": front index (File 3) unparseable: {e}"
    ))
}

/// The Layout a verify walks: the tape's own plan, rebuilt from its front
/// index's entries (File 3, as the tape map read it), `fi_true_len` its
/// length with its NUL padding stripped (`volume-format-v3.md` §5). File 3's
/// own entry takes that true length (the entry omits it, self-referentially,
/// by design); the seal marker's stays unsized, since the front index gives
/// it none (§4).
fn layout_from_entries(
    label: &str,
    block_size: u64,
    fi_true_len: u64,
    parsed_fi: &[format::ParsedIndexEntry],
) -> Result<Layout> {
    let mut entries: Vec<LayoutEntry> = Vec::with_capacity(parsed_fi.len());
    for p in parsed_fi {
        let kind = ZoneKind::from_type_label(&p.type_label).ok_or_else(|| {
            TapectlError::Other(format!(
                "volume \"{label}\": front index position {} has an unrecognized type \"{}\"",
                p.position, p.type_label
            ))
        })?;
        entries.push(LayoutEntry {
            position: p.position,
            // File 3's own true length is the one fact this reconstruction
            // takes from a source other than the parsed entry (its own
            // entry omits it, self-referentially, by design).
            size_bytes: if p.position == 3 {
                Some(fi_true_len)
            } else {
                p.size_bytes
            },
            sha256: p.sha256_encrypted.clone(),
            kind,
            // Not read by `chain_walk` (position/kind/size_bytes/sha256
            // only) — this reconstruction has no real backing file per
            // entry, so there is nothing truer to put here.
            source: ContentSource::Generated,
        });
    }

    Ok(Layout {
        label: label.to_string(),
        volume_uuid: String::new(),
        media_type: String::new(),
        block_size,
        // Unused by `chain_walk` (capacity is a build/validate-time concern).
        budget: CapacityBudget {
            available_bytes: 0,
            reserve_bytes: 0,
            plan_bound_bytes: None,
            span_tail_from: None,
        },
        entries,
    })
}

/// A File 3 that [`verify_contacted`] could not make its Layout of (DI-5,
/// #613): its true length when its bytes came back, and why.
struct DamagedFrontIndex {
    /// The bytes read, NUL padding stripped (`volume-format-v3.md` §5);
    /// `None` when the read failed and no length is known.
    true_len: Option<u64>,
    why: String,
}

impl DamagedFrontIndex {
    /// The finding this first read is: `front_index_unreadable`, which
    /// proves nothing about the medium (`MismatchKind::proves_medium_bad`).
    fn finding(&self) -> crate::store::Mismatch {
        crate::store::Mismatch {
            position: 3,
            kind: crate::store::MismatchKind::FrontIndexUnreadable,
            expected: "front index present, readable and parseable".to_string(),
            actual: self.why.clone(),
        }
    }
}

/// Where the seal is planned when File 3 is damaged (`volume-format-v3.md`
/// §1.2 rule 6; DI-5, #613): File 0's `[layout] seal_marker`
/// (`file0_seal_marker`, from the contact's one File 0 read: File 0 is not
/// read again, ADR-0012 item 350, Q48), else the file after the catalog's
/// `ended_after`. `None` when neither says.
fn planned_seal_of_damaged(
    file0_seal_marker: Option<i32>,
    ended_after: Option<u32>,
) -> Option<u32> {
    file0_seal_marker
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p > 3 && ended_after.is_none_or(|k| k < p))
        .or_else(|| ended_after.map(|k| k + 1))
}

/// The Layout a verify walks when File 3 is damaged (`volume-format-v3.md`
/// §6 steps 1 and 2; DI-5, #613): File 3 at the true length its first read
/// gave, and the seal at its `planned` position
/// ([`planned_seal_of_damaged`]), so the chain walk reads the seal and
/// hashes File 3 against the seal's `front_index_sha256` before it parses
/// it. A File 3 that does not match is `front_index_diverges_from_seal`, the
/// quarantine the walk makes of it wherever it meets it; one that matches
/// and still does not parse is `front_index_unreadable`.
///
/// `None` when File 3 did not read (no true length is known, and a later
/// read hashed at a guessed length could make a quarantine of a transient
/// error) or when no seal is planned: File 3 is then not judged against the
/// seal, and the first read's finding is the verdict.
fn damaged_front_index(
    label: &str,
    block_size: u64,
    damaged: &DamagedFrontIndex,
    planned: Option<u32>,
) -> Option<Layout> {
    let true_len = damaged.true_len?;
    let Some(planned) = planned else {
        warn!(target: LOG_TARGET,
            label,
            "no seal position is known (File 0 states none, and the catalog records no \
             ended_after): File 3 is not judged against the seal"
        );
        return None;
    };
    let entry = |position: u32, kind: ZoneKind, size_bytes: Option<u64>| LayoutEntry {
        position: position as i32,
        size_bytes,
        sha256: None,
        kind,
        source: ContentSource::Generated,
    };
    Some(Layout {
        label: label.to_string(),
        volume_uuid: String::new(),
        media_type: String::new(),
        block_size,
        // Unused by `chain_walk`, as in `layout_from_entries`.
        budget: CapacityBudget {
            available_bytes: 0,
            reserve_bytes: 0,
            plan_bound_bytes: None,
            span_tail_from: None,
        },
        entries: vec![
            entry(3, ZoneKind::FrontIndex, Some(true_len)),
            entry(planned, ZoneKind::SealMarker, None),
        ],
    })
}

/// Whether the seal at `position` (§1.2 rule 6: there, or the last file
/// when the medium ends before it) reads, is one rule 6 accepts there
/// ([`crate::volume::tape_map::accepts`], #644), and names volume `label`:
/// the third way a verify's contact identifies its tape (#613, #164). The
/// seal carries the label only. A seal that states what this tapectl does
/// not know still names its volume (rule 6 accepts it anywhere); the walk
/// judges the rest of it.
fn seal_names(store: &mut dyn Store, position: u32, label: &str) -> bool {
    crate::volume::tape_map::find_seal(store, position)
        .accepted()
        .is_some_and(|(_, seal)| seal.volume == label)
}

/// Map a [`crate::store::MismatchKind`] onto the fixed `verification_results.
/// result` vocabulary (`001_initial.sql`: passed / failed_checksum /
/// failed_read / failed_decrypt / skipped).
///
/// The v2 chain walk has eight failure kinds and the column has five values,
/// none of them added for it, so this is a lossy projection by construction.
/// It is lossy in the SAFE direction — the true kind is always written to
/// `notes` — and the split follows what the disagreement actually IS: two
/// kinds compare sha256 hashes (`failed_checksum`), the other six are the
/// bytes not being readable or not being what the map said (`failed_read`).
///
/// Issue #239 moved a case across this line on BOTH paths, deliberately: a
/// content read error or short read used to arrive as `ContentHashMismatch`
/// and so recorded `failed_checksum` with `"read failed: …"` sitting in
/// `expected_sha256`. As `ContentUnreadable` it records `failed_read` with
/// both hash columns NULL, which is what actually happened.
/// `failed_decrypt` is never produced: the chain walk is KEYLESS by design
/// (ADR-0007), so it never attempts a decryption that could fail.
fn mismatch_result(kind: crate::store::MismatchKind) -> &'static str {
    if kind.compares_hashes() {
        "failed_checksum"
    } else {
        "failed_read"
    }
}

pub fn volume_verify(
    conn: &Connection,
    config: &Config,
    label: &str,
    device: &str,
    block_size: usize,
    tier: Tier,
) -> Result<VerifyReport> {
    let volume_id: i64 = queries::volume_id(conn, label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(label.to_string()))?;

    // Issue #376: the verify is a session on this volume too — held for the
    // whole readback, so no abort, resume or second verify acts on the
    // volume under it, and refused while a write or confirm holds it.
    let _volume_lock = crate::staging::lock::acquire_volume(conn, volume_id, label)?;

    // LENIENT (ADR-0010): verify is a read path and must keep working with
    // no backend configured for this device. It no longer reads a capacity
    // at all (issue #407): it opens the drive read-only, and a read-only
    // store is never asked for one. The post-command sweep resolves its own
    // backend inside the seam through `health_backend` (issues #187, #342).

    // Issue #166: refuse before the store is opened if this drive cannot
    // read the loaded medium — the same fact check every other read path
    // now applies. LENIENT the same way the rest of this function is: no
    // backend, or nothing detected, and this proceeds (ADR-0010's read-path
    // leniency / the DR path, ADR-0005).
    //
    // Both of this path's MAM reads are HELD in `check` and journalled when
    // the contact opens inside `volume_verify_with_store` (issue #297); a
    // refusal before then journals them with no contact, on drop.
    let check = ReadCheck::check(conn, config, Operation::VolumeVerify, device)?;
    // READ-ONLY (issue #407), like every other read path. Verify only ever
    // reads, and a sealed tape is rightly shelved with its write-protect tab
    // set: the read-write open this used (plus a compression MODE SELECT)
    // was refused by st with EROFS on exactly such a tape.
    let mut drive = check.open(block_size)?;
    let (store, site) = drive.parts();

    // The post-command sweep is INSIDE the seam since issue #342 — see
    // `volume_verify_with_store`. Nothing here may run between the seam
    // returning and this function returning that could shadow its result:
    // the sweep already ran on whichever outcome the `?` propagates.
    volume_verify_with_store(conn, store, label, volume_id, block_size, tier, site)
}

/// [`volume_verify`] for the tape that is loaded, named by no label (issue
/// #435): File 0 identifies the volume, and this finds it in the catalog by
/// uuid. Returns the volume it found with the report.
///
/// The drive is opened exactly as [`volume_verify`] opens it, and File 0 is
/// read once, on that store — the read `verify_contacted` makes at contact
/// in any case, handed to it rather than made twice ([`loaded::Peeked`]; a
/// second read would be a rewind, which `volume::cost_budget` pins). A tape
/// this catalog does not know is refused naming what File 0 says — as a
/// recorded `failed` contact, since the drive was opened and File 0 read
/// (issue #442). The volume's session lock is taken once the volume is
/// known, so after the File 0 read rather than before the drive opens as
/// with a label; the st driver's own exclusive open is what kept a second
/// process off the drive until then.
pub(crate) fn volume_verify_loaded(
    conn: &Connection,
    config: &Config,
    device: &str,
    block_size: usize,
    tier: Tier,
) -> Result<(loaded::LoadedVolume, VerifyReport)> {
    // The holder, the MAM read and the store open are `volume_verify`'s own,
    // in its order: the no-medium check first, so an empty drive is refused
    // before the first touch of it.
    let check = ReadCheck::check(conn, config, Operation::VolumeVerify, device)?;
    let mut drive = check.open(block_size)?;
    let (store, site) = drive.parts();
    verify_loaded_with_store(conn, store, block_size, tier, site)
}

/// [`volume_verify_loaded`] minus the tape device, for a `MemStore` or a
/// `FakeTape`-backed store: find the volume File 0 names, announce it, take
/// its session lock, and verify it on a store that already holds the File 0
/// it read.
///
/// **The contact opens first** (issue #442), before File 0 is read, as a
/// labelled verify's does: the drive is open, so any refusal from here on —
/// a tape the catalog does not know, a volume with a session live — is a
/// contact, closed `failed` with its reason through the same
/// [`close_verify_contact`] a failed verify uses. It cannot name a volume
/// yet; the volume is attached once the catalog has resolved it by uuid
/// ([`ContactGuard::record_volume`](contact::ContactGuard::record_volume)).
/// Exactly one contact either way: the verify that follows is
/// [`verify_contacted`] on this guard, not a second `site.open`.
pub(crate) fn verify_loaded_with_store(
    conn: &Connection,
    store: &mut dyn Store,
    block_size: usize,
    tier: Tier,
    site: ContactSite<'_>,
) -> Result<(loaded::LoadedVolume, VerifyReport)> {
    let open = site.open_contact(conn, None);
    let (found, mut peeked) = match loaded::identify(conn, store) {
        Ok(identified) => identified,
        Err(e) => return refuse_verify_contact(conn, open, &site, None, tier, e),
    };
    open.record_volume(found.volume_id);
    let volume = Some((found.volume_id, found.label.as_str()));
    loaded::announce("verifying", &found);
    // Issue #376: the verify is a session on this volume, as with a label.
    let _volume_lock =
        match crate::staging::lock::acquire_volume(conn, found.volume_id, &found.label) {
            Ok(lock) => lock,
            Err(e) => return refuse_verify_contact(conn, open, &site, volume, tier, e),
        };
    let mut r = verify_contacted(
        conn,
        &mut peeked,
        &found.label,
        found.volume_id,
        block_size,
        tier,
        &site,
    );
    close_verify_contact(conn, open, &site, volume, tier, &mut r);
    Ok((found, r?))
}

/// Close a verify contact whose work never began: `e` is why. The refusal
/// goes out unchanged, after the contact is closed `failed` and swept like
/// any other.
fn refuse_verify_contact<T>(
    conn: &Connection,
    open: OpenContact<'_>,
    site: &ContactSite<'_>,
    volume: Option<(i64, &str)>,
    tier: Tier,
    e: TapectlError,
) -> Result<T> {
    let mut r = Err(e);
    close_verify_contact(conn, open, site, volume, tier, &mut r);
    match r {
        Err(e) => Err(e),
        Ok(_) => unreachable!("closing a refusal leaves it a refusal"),
    }
}

/// [`volume_verify`] minus the tape device: everything from the front-index
/// read through the `verification_sessions` / `verification_results` rows,
/// and the one post-command sweep.
///
/// Split out for the reason ADR-0006 gives generally and
/// [`volume_identify`] already demonstrates: with a `&mut dyn Store` the
/// whole verify path — including its DB bookkeeping — is exercisable against
/// a `MemStore` with no hardware, which is how issue #142's per-mismatch
/// recording is tested at all. `volume_verify` keeps the drive-only part
/// (opening the device).
///
/// The sweep moved in here from `volume_verify` (issue #342): out there it
/// sat after `volume_verify_with_store(..)?`, so a verify that FAILED — a
/// front index that would not read, a store error — closed its contact
/// `failed` and took no sweep and no `health_logs` row, on precisely the
/// contact whose read-error counters the record most wants. In here it runs
/// after the guard has closed, on every outcome, the same shape as every
/// read path's ([`OpenContact::end`]); and it can be driven with a `MemStore`
/// and a fixture drive through the site's two probe seams, which the old
/// placement ("needs the drive's sg node, which a `MemStore` does not
/// have") predated.
pub fn volume_verify_with_store(
    conn: &Connection,
    store: &mut dyn Store,
    label: &str,
    volume_id: i64,
    block_size: usize,
    tier: Tier,
    site: ContactSite<'_>,
) -> Result<VerifyReport> {
    let open = site.open_contact(conn, Some(volume_id));
    let mut r = verify_contacted(conn, store, label, volume_id, block_size, tier, &site);
    close_verify_contact(conn, open, &site, Some((volume_id, label)), tier, &mut r);
    r
}

/// Everything a verify contact does once its work has ended, on EVERY
/// outcome: close the contact, take the one post-command sweep, record the
/// read-error rate and the phase timings. `r` is the verify's result, left
/// in place (with `contact_id` and `drive_health_note` filled in when it is
/// an `Ok`).
///
/// Split out of [`volume_verify_with_store`] for issue #442: a verify that
/// names no volume ([`verify_loaded_with_store`]) opens its contact before
/// it knows which volume the loaded tape is, and a refusal after the drive
/// was opened — a tape the catalog does not know, a lock held — has to
/// close that contact through exactly this, or the sweep and the closing
/// would be written twice. `volume` is `None` for a contact that never
/// resolved one; it then records no phase timings against a volume (as
/// `restore raw-volume`, which names none, records none).
fn close_verify_contact(
    conn: &Connection,
    open: OpenContact<'_>,
    site: &ContactSite<'_>,
    volume: Option<(i64, &str)>,
    tier: Tier,
    r: &mut Result<VerifyReport>,
) {
    // ONE post-command sweep per verify contact (ADR-0013: "every contact
    // takes one post-command sweep"), on EVERY outcome — `r` is a value
    // here, not a `?`, so a failed verify is swept exactly as a clean one.
    // Post-command and attached by contact id: `OpenContact::end` closes the
    // contact first (worded by `VerifyFollow::ending`), then sweeps. The
    // sweep's trigger and its kind of reading are the site's operation's,
    // as on every read path; verify spells neither (issue #650 D7).
    // Best-effort throughout: nothing here can fail the verify.
    //
    // Issue #187: the ONE canonicalising resolver (`health_backend`), the
    // same one `volume write`/`volume resume` use, so a by-id `--device`
    // finds its backend — and when none resolves, SAY so on the report
    // rather than silently recording nothing (the DR machine with keys and
    // no `drive add`, ADR-0005: the verify itself is unaffected).
    // `session_id` (issue #295) names the `verification_sessions` row a
    // completed verify made; a failed one names none (one stopped during
    // its readback leaves its row `aborted`, issue #410).
    open.end(
        conn,
        site,
        r,
        &mut VerifyFollow {
            conn,
            device: site.device(),
            volume,
            tier,
        },
        // Issue #386: this verify's phases, on every outcome — against its
        // volume, or (no volume to record them against) in the session log.
        Timings::VolumeOrDrain("volume verify"),
    );
}

/// A verify contact's part besides its work ([`close_verify_contact`]).
struct VerifyFollow<'v> {
    conn: &'v Connection,
    device: &'v str,
    volume: Option<(i64, &'v str)>,
    tier: Tier,
}

impl crate::tape::contact_runner::Follow<VerifyReport> for VerifyFollow<'_> {
    fn ending(&self, r: &Result<VerifyReport>) -> Ending {
        // NOT `finish_result` (issue #296). A verify that found mismatches
        // returns `Ok(report)` with `report.failed > 0` — the non-zero exit is
        // `verify_exit_code`'s job, one layer up — and `finish_result` would
        // read that `Ok` as OUTCOME_OK. Migration 020 says this table exists for
        // "the 2031 operator holding a tape with two uncorrected read errors";
        // a contact that found errors and recorded `ok` is precisely the
        // confident wrong answer that migration's own prose objects to.
        match r {
            Ok(report) if report.failed > 0 => Ending {
                outcome: contact::OUTCOME_FAILED,
                detail: Some(format!(
                    "{} of {} files mismatched",
                    report.failed, report.checked
                )),
            },
            _ => Ending::of(r),
        }
    }

    /// The volume the contact resolved, and the `verification_sessions` row
    /// a completed verify made (issue #295); a failed one names none (one
    /// stopped during its readback leaves its row `aborted`, issue #410).
    fn names(
        &self,
        r: &Result<VerifyReport>,
        _contact_volume: Option<i64>,
    ) -> (Option<i64>, Option<i64>) {
        (
            self.volume.map(|(id, _)| id),
            r.as_ref().ok().and_then(|report| report.session_id),
        )
    }

    /// Carried out on the report (issue #296): the guard is gone after the
    /// close, and the operator reads it back from `volume verify --json`.
    fn after_close(&mut self, contact_id: Option<i64>, r: &mut Result<VerifyReport>) {
        if let Ok(report) = r.as_mut() {
            report.contact_id = contact_id;
        }
    }

    fn after_sweep(&mut self, contact_id: Option<i64>, swept: Swept, r: &mut Result<VerifyReport>) {
        // Issue #187: when no backend claims the device, SAY so on the
        // report rather than silently recording nothing (the DR machine with
        // keys and no `drive add`, ADR-0005: the verify itself is
        // unaffected). ADR-0012 item 220: a read path; the sweep's note said
        // it once.
        // Review 15 delta w1-tape-2: a backend that is configured but fails
        // #329's pairing check is named with its problem, never as missing.
        let note = match &swept {
            Swept::Taken => None,
            Swept::Unattributed => Some(format!(
                "no [[backends.lto]] entry configured for device {}; drive health \
                 (sg_logs) was not collected. The verification above is unaffected.",
                self.device
            )),
            Swept::Unpaired(why) => Some(format!("{why} The verification above is unaffected.")),
        };
        if let (Some(note), Ok(report)) = (note, r.as_mut()) {
            report.drive_health_note = Some(note);
        }
        let conn = self.conn;
        // Issue #421 (ADR-0012 2026-10-06 item 12): the read errors the drive
        // corrected during this verify, per GiB read, from the page 0x03 the
        // sweep above just journalled — recorded for a FULL verify that made a
        // session, so `audit` and `report health` can trend them per cartridge.
        // Issue #495: per GiB of the bytes this verify's readback read
        // (`VerifyReport::verify_bytes`), never page 0x03's own parameter 5,
        // which counts data sets on the HP drive.
        // Not for `--quick` (Tier::Navigable): it reads File 0, the front index
        // and the seal, a few MB, and a rate over that sample is 0 or huge —
        // either one beside full readbacks flags a healthy cartridge or hides a
        // real rise. #421's figure is "the delta over the readback", and a
        // quick verify has none.
        if self.tier == Tier::Integrity {
            if let (
                Ok(
                    report @ VerifyReport {
                        session_id: Some(session_id),
                        ..
                    },
                ),
                Some((volume_id, label)),
            ) = (&*r, self.volume)
            {
                crate::tape::read_errors::record_for_verify(
                    conn,
                    contact_id,
                    *session_id,
                    volume_id,
                    label,
                    self.tier,
                    report.verify_bytes,
                );
            }
        }
    }
}

/// [`volume_verify_with_store`] minus the contact bookkeeping — the verify
/// itself, unchanged.
fn verify_contacted(
    conn: &Connection,
    store: &mut dyn Store,
    label: &str,
    volume_id: i64,
    block_size: usize,
    tier: Tier,
    site: &ContactSite<'_>,
) -> Result<VerifyReport> {
    // CORROBORATE FIRST, before reading anything else (issue #164). A
    // verification session is CONTEXT.md's *Evidence*, and evidence recorded
    // against the wrong volume is worse than no evidence, because it
    // refreshes a staleness clock that gates nothing else. This ran on
    // whatever tape was in the drive and wrote a `passed` row for the volume
    // whose label was typed.
    //
    // The refusal returns HERE — before the front-index read, before
    // `confirm`, and long before the transaction below — so "no
    // `verification_sessions` row" holds structurally rather than by a
    // cleanup step that could be forgotten. Quarantine is for the volume
    // whose claims were contradicted, never the innocent one whose label was
    // typed, so nothing is recorded against either.
    //
    // Unlike the write path this DOES offer File 0: verify has no consent
    // gate to pre-empt, and File 0's label/uuid is the cheapest statement
    // there is of "this is not the tape you named".
    //
    // And File 0's claims (#476, ADR-0012 2026-10-06 item 15): a tape that
    // requires a feature this tapectl does not know, or states another
    // magic or layout, is refused here with the text `restore raw-volume`
    // and `catalog rebuild` give, from the File 0 this read already has. It
    // is an `Err` before the session row below exists, so it records no
    // evidence, quarantines nothing, and exits 3 (inconclusive) like every
    // other error a verify stops on (`ErrorContract::Verify`) — a tape this
    // tapectl cannot read is not a medium proven bad. A SEAL that requires
    // an unknown feature is the chain walk's own finding (`SealUnreadable`)
    // and stays so.
    let phase = progress::phase("identify", None);
    let file0 = binding::read_file0_facts(store).readable()?;
    // #613 (#164's rule, after DI-2 and DI-5): a verify records a session,
    // and so a failed one or a quarantine, only against a tape this contact
    // positively identified as this volume: (a) File 0's uuid is the
    // catalog's for it (its label, where the catalog has no uuid), or (b) the drive's chip serial is the one the
    // catalog records for its bound cartridge, or (c) the seal reads and
    // names this label (asked below, only when (a) and (b) do not hold).
    // Taken before corroboration, which may teach a serial-less row the
    // medium's serial: a serial learnt now identifies nothing.
    let claim = binding::claim_for_volume(conn, volume_id, label)?;
    // (a) also holds, where the catalog records no uuid for the volume, when
    // File 0 parsed and names this label: the label alone, as the seal's (c).
    let by_uuid = match (&file0.uuid, &claim.volume_uuid) {
        (Some(tape), Some(catalog)) => tape == catalog,
        (Some(_), None) => file0.label.as_deref() == Some(label),
        (None, _) => false,
    };
    let by_serial = matches!(
        (
            site.medium_serial(),
            claim.bound.as_ref().and_then(|b| b.serial_number.as_deref()),
        ),
        (Some(medium), Some(recorded)) if medium == recorded
    );
    // Kept for a damaged File 3's seal plan, from this one read (Q48).
    let file0_seal_marker = file0.seal_marker;
    let medium = binding::MediumFacts::new(site.medium_serial().map(str::to_string), file0);
    binding::corroborate_volume(conn, volume_id, label, &medium)?;

    // Read File 3 (front index) raw; its true (pre-padding) length is
    // recovered by stripping trailing NUL padding — the same trick
    // `volume_identify` already uses for File 0, and the sanctioned
    // cross-tool byte contract for File 3 specifically
    // (`volume-format-v3.md` §5: "a reader recovering File 3 from a padded
    // tape read obtains the same bytes by stripping trailing NUL padding").
    // Bounded (issue #400): read no further than `SMALL_FILE_CAP`.
    //
    // DI-5 (#613; `volume-format-v3.md` §6 steps 1 and 2): a File 3 that does
    // not read, or that this tapectl cannot make its Layout of, is no `Err`
    // here. The verify makes its session, reads the seal and hashes File 3
    // against the seal's `front_index_sha256` before it parses it
    // ([`damaged_front_index`] below), and records what it found.
    //
    // A File 3 that parses and is not self-consistent (item 347 R3) is still
    // the Layout this verify walks: the chain walk runs the same check over
    // the File 3 it reads and records each violation as
    // `front_index_inconsistent`, the finding that proves the medium bad
    // (item 349 Q33 holds the map to verify's check, not verify to the map).
    let front = match tape_map::read_front_index(store, tape_map::FRONT_INDEX_POSITION) {
        tape_map::FrontIndexRead::Read(fi)
        | tape_map::FrontIndexRead::Inconsistent { index: fi, .. } => layout_from_entries(
            label,
            block_size as u64,
            // File 3's size in the Layout is its true bytes' length, the
            // bytes a seal's `front_index_sha256` binds, as the damaged arms
            // below and every reader of the tape map measure it (backlog
            // P1): not the length of its lossy text, which counts a byte
            // that is not UTF-8 as three.
            fi.true_bytes().len() as u64,
            &fi.doc.files,
        )
        .map_err(|e| DamagedFrontIndex {
            true_len: Some(fi.true_bytes().len() as u64),
            why: e.to_string(),
        }),
        tape_map::FrontIndexRead::Unparsed { error, bytes } => Err(DamagedFrontIndex {
            true_len: Some(format::without_nul_padding(&bytes).len() as u64),
            why: front_index_unparseable(label, &error).to_string(),
        }),
        tape_map::FrontIndexRead::Unreadable(e) => Err(DamagedFrontIndex {
            true_len: None,
            why: format!("volume \"{label}\": front index (File 3) did not read: {e}"),
        }),
    };

    phase.done();

    // Issue #410: a full verify keeps a checkpoint per file it reads back
    // clean, as it goes, and continues an interrupted full readback of this
    // volume (a verify's or a write's confirm) rather than starting over.
    // So the session row exists from the start, `in_progress` — inserted
    // only now, after the corroboration above, so a wrong tape still
    // records nothing (#164) — and is completed below. A verify stopped
    // part-way leaves it `aborted`, which is what the next full verify
    // continues. The continuation is read before the row exists, which
    // would otherwise be "the latest" itself.
    let resume = match tier {
        Tier::Integrity => session::interrupted_readback(
            conn,
            volume_id,
            Some(site.config().defaults.verify_interval_days),
        )?,
        Tier::Navigable => None,
    };
    if let Some(r) = &resume {
        info!(target: LOG_TARGET,
            label,
            files = r.checkpoints.passed.len(),
            "continuing an interrupted full readback: files it read back clean are not read \
             again if the front index is unchanged"
        );
    }
    // #420 (`volume-format-v3.md` §5.1 R1, §6): where the catalog says this
    // volume's tape ended, read before the session row exists so a bad value
    // records nothing. The walk reads the seal at `ended_after + 1` and
    // no position after it, and checks the seal states the same; NULL is a
    // full seal (the planned M-1).
    let ended_after = conn
        .query_row(
            "SELECT ended_after FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .map(|k| {
            u32::try_from(k).map_err(|_| {
                TapectlError::Other(format!(
                    "volume \"{label}\": the catalog records ended_after = {k}, which is no \
                     tape position"
                ))
            })
        })
        .transpose()?;
    // DI-5: the Layout the walk compares, and, when File 3 could not be made
    // one, what its first read found. That Layout is then
    // [`damaged_front_index`]'s (File 3 and the seal), or none when File 3
    // cannot be judged against the seal at all.
    let (layout, damaged, damaged_planned) = match front {
        Ok(layout) => (Some(layout), None, None),
        Err(d) => {
            warn!(target: LOG_TARGET,
                label,
                "{}: verify reads the seal and judges File 3 by the hash the seal binds \
                 (volume-format-v3.md §6)",
                d.why
            );
            let planned = planned_seal_of_damaged(file0_seal_marker, ended_after);
            (
                damaged_front_index(label, block_size as u64, &d, planned),
                Some(d),
                planned,
            )
        }
    };
    // #613: (c), the seal, asked only of a tape neither File 0's uuid nor the
    // chip serial identified. Its position is where the walk reads it: the
    // file after `ended_after`, else the planned one (File 3's, or File 0's
    // when File 3 is damaged). A tape nothing identified records nothing:
    // an `Err`, as before the session row exists, exit 3.
    if !(by_uuid || by_serial) {
        let seal_at = ended_after.map(|k| k + 1).or(damaged_planned).or_else(|| {
            layout.as_ref().and_then(|l| {
                l.entries
                    .iter()
                    .find(|e| matches!(e.kind, ZoneKind::SealMarker))
                    .and_then(|e| u32::try_from(e.position).ok())
            })
        });
        if !seal_at.is_some_and(|p| seal_names(store, p, label)) {
            let found = damaged
                .as_ref()
                .map(|d| format!("{}. ", d.why))
                .unwrap_or_default();
            return Err(TapectlError::Other(format!(
                "{found}volume \"{label}\": nothing on the tape showed it to be volume \
                 \"{label}\" (File 0 gave no uuid the catalog has for it, the drive reported \
                 no serial the catalog records for its cartridge, and no seal read that names \
                 it), so nothing is recorded against it"
            )));
        }
    }
    let damaged = damaged.map(|d| d.finding());
    // Issue #386: the readback is the phase that takes hours; a quick
    // verify reads no content file, so only a full one has a byte total —
    // on a short tape, of the files the walk reads (#420). This Layout is
    // the front index's, whose seal is unsized: the total leaves it out
    // (#496), where it once made the whole total `None`.
    let total = match (tier, &layout, &damaged) {
        (Tier::Integrity, Some(layout), None) => readback_bytes(layout, ended_after),
        _ => None,
    };
    // Issue #495: what this contact's readback reads, for the read-error
    // rates — only when it reads the whole tape (a full verify that
    // continues nothing). The same sum as the total (#496).
    let verify_bytes = match (tier, &resume) {
        (Tier::Integrity, None) => total,
        _ => None,
    };
    // ADR-0012 item 218 (OQ15): when this volume was last read back in full
    // — a write's full confirm counts, and so does an earlier full verify —
    // said before the read, read before this verify's own row exists, and
    // then the read goes on: a verify never asks.
    let last_full_read = last_full_read(conn, volume_id)?;
    eprintln!(
        "{}",
        last_full_read_line(label, last_full_read.as_ref(), tier)
    );
    conn.execute(
        "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
         VALUES (?1, ?2, 'in_progress')",
        params![volume_id, tier.verify_type()],
    )?;
    let session_id = conn.last_insert_rowid();
    let record = |c: crate::store::Checkpoint<'_>| {
        session::record_checkpoint(conn, session_id, resume.as_ref(), c)
    };
    let plan = ConfirmPlan::new(tier)
        .resuming(session::Continuation::checkpoints(resume.as_ref()))
        .with_ending(ended_after);
    let plan = match tier {
        Tier::Integrity => plan.checkpointing(&record),
        Tier::Navigable => plan,
    };

    let phase = progress::phase("verify", total);
    let walked = match &layout {
        Some(layout) => store.confirm_with(layout, plan),
        None => Ok(crate::store::Evidence {
            tier,
            files_checked: 0,
            files_passed: 0,
            mismatches: Vec::new(),
        }),
    };
    let mut evidence = match walked {
        Ok(evidence) => evidence,
        Err(e) => {
            // Stopped (a signal, issue #404) or failed before a verdict:
            // nothing was concluded, and what was read back clean stays
            // recorded for the next full verify to continue.
            if let Err(db) = conn.execute(
                "UPDATE verification_sessions SET outcome = 'aborted'
                 WHERE id = ?1 AND outcome = 'in_progress'",
                params![session_id],
            ) {
                warn!(target: LOG_TARGET, error = %db, "could not mark the stopped verify `aborted` (the next open's sweep will)");
            }
            return Err(e);
        }
    };
    phase.done();
    // DI-5: a File 3 whose first read this verify could not make its Layout
    // of never passes. When the walk found nothing of its own (File 3 not
    // judged at all, or a second read that read whole), the first read's
    // finding is the verdict: `front_index_unreadable`, which says nothing
    // about the medium.
    if let Some(finding) = damaged {
        if evidence.mismatches.is_empty() {
            evidence.mismatches.push(finding);
        }
    }

    let outcome = if evidence.mismatches.is_empty() {
        "passed"
    } else {
        "failed"
    };
    // One transaction (issue #142): the session aggregate and the per-mismatch
    // detail describe the same verify, so a crash between them must leave
    // neither rather than a session claiming "3 failed" with nothing to name
    // them — which is precisely the state this change exists to end. (A
    // crash leaves the row `in_progress`, which the next open's sweep marks
    // `aborted`: no outcome is ever claimed without its detail.)
    let tx = conn.unchecked_transaction()?;
    // ADR-0012 2026-10-07 item 1: a continued readback is dated from its
    // oldest read, not from when this verify began.
    tx.execute(
        &format!(
            "UPDATE verification_sessions
         SET outcome = ?1, completed_at = datetime('now'),
             slices_checked = ?2, slices_passed = ?3, slices_failed = ?4,
             {}
         WHERE id = ?5",
            session::STARTED_AT_FROM_CHECKPOINTS
        ),
        // Review 15 #44: tape files, as the walk counted them; the
        // columns keep their `slices_*` names until a batched 002.
        params![
            outcome,
            evidence.files_checked as i64,
            evidence.files_passed as i64,
            failed_files(&evidence) as i64,
            session_id,
        ],
    )?;
    record_verification_results(&tx, session_id, volume_id, &evidence)?;
    // Issue #234, in the SAME transaction and for the same reason the
    // comment above gives: a `quarantined` status with no
    // `verification_sessions` row justifying it — or a session row claiming
    // a proven-bad medium with the volume still counting as a copy — is the
    // same defect, one level up. They describe one verify; a crash must
    // leave neither.
    let quarantine = quarantine_on_medium_evidence(&tx, volume_id, label, &evidence)?;
    // The inverse half (ADR-0012's 2026-09-18 amendment, issue #268), in the
    // SAME transaction and for the same reason the comment above gives: the
    // session row and the condition it justifies describe one verify, so a
    // crash must leave neither. Exactly one of these two can do anything on
    // any given run -- `quarantine_on_medium_evidence` needs a mismatch that
    // proves the medium bad, this one needs no mismatches at all.
    let cleared = clear_condition_on_clean_full_verify(&tx, volume_id, label, tier, &evidence)?;
    // ADR-0012 2026-10-06 item 24 (#392): a full readback that passed —
    // continued from an interrupted one (#410) or not — has read back every
    // completed write on this volume. A quick verify reads none of them.
    // ADR-0012 2026-10-07 item 33 (#423): and records whatever the write
    // that sealed this copy left unrecorded, from the front index it just
    // proved and the catalog's own rows — in the same transaction, so the
    // figures and the event saying so stand or fall with this session.
    // 1.7.0 (#478; `layout-session.md` "From 1.7.0", ADR-0012 item 127): a
    // `range` write it read back in full is marked as a completed one is. The
    // full readback walks the tape to its end, so every `written` slice of a
    // range was read; its `pending` positions were never on the tape.
    let mut figures = None;
    // A verify passes only on File 3's own Layout (DI-5: a damaged one never
    // passes, above), so `layout` is that Layout here.
    if let (Tier::Integrity, true, Some(layout)) = (tier, evidence.mismatches.is_empty(), &layout) {
        tx.execute(
            &format!(
                "UPDATE writes SET write_verified = 1
             WHERE volume_id = ?1 AND {holds_bare}",
                holds_bare = crate::policy::coverage::holds_slices_bare()
            ),
            params![volume_id],
        )?;
        figures = super::figures::record_after_verify(&tx, volume_id, label, layout, session_id)?;
    }
    tx.commit()?;

    for m in &evidence.mismatches {
        warn!(target: LOG_TARGET,
            position = m.position,
            kind = m.kind.label(),
            expected = %m.expected,
            actual = %m.actual,
            "verify mismatch"
        );
    }

    Ok(VerifyReport {
        session_id: Some(session_id),
        // Filled by `volume_verify_with_store`, which holds the guard.
        contact_id: None,
        checked: evidence.files_checked as usize,
        passed: evidence.files_passed as usize,
        failed: failed_files(&evidence),
        mismatches: evidence.mismatches,
        quarantine,
        cleared,
        figures,
        // Set by `volume_verify`, which is the only caller with a device and
        // a backend to resolve; this store-injectable half has neither.
        drive_health_note: None,
        verify_bytes,
        last_full_read,
    })
}

/// Read and display the ID thunk from a tape. Reads File 0 as raw text
/// (magic + label, whatever version) — no version-dispatch logic needed
/// here: v1 and v2 thunks are both plain text an heir reads with `dd | tr -d
/// '\0'`, and the v2 magic (`tapectl-volume-v2`) already self-identifies
/// within that text (`v2-open-questions.md` §2.7: "volume_identify reads
/// File 0 only... needs the v2 magic accepted alongside v1" — true by
/// construction, since this never parses the magic at all).
///
/// Takes an already-open `store` (ADR-0006) — the caller opens
/// `TapeStore::open_read` (or, in tests, hands in a `MemStore`), so this
/// function is directly unit-testable with no tape device.
pub fn volume_identify(store: &mut dyn Store) -> Result<String> {
    // Bounded (issue #400): read no further than `SMALL_FILE_CAP`.
    let data = tape_map::read_file0(store)?;
    let text = String::from_utf8_lossy(&data).to_string();
    Ok(text.trim_end_matches('\0').to_string())
}

/// [`volume_identify`], corroborated against the catalog **where there is a
/// catalog row to compare against** (ADR-0012, issue #193).
///
/// A separate function rather than parameters on [`volume_identify`], for
/// the reason that function's own doc gives: it is the DB-less File 0
/// reader, mirrored by `volume::raw`, and an heir path that needs no
/// `Connection` is the point of it. This wraps it for the ordinary operator,
/// who does have a catalog and would rather be told the tape in the drive is
/// bound to a different cartridge than read it off the screen themselves.
///
/// Absence-tolerant throughout, and more so than any other contact, since
/// `identify` is what an operator runs precisely when they do not know what
/// is loaded: a File 0 naming a volume this catalog has never heard of is
/// not a contradiction — it is the answer — so it prints and returns `Ok`.
pub fn volume_identify_corroborated(
    conn: &Connection,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<Identified> {
    // `volume_id` is NULL here, deliberately: `identify` takes no label and
    // runs against whatever tape is loaded, which is one of the two cases
    // migration 020 names for the column being nullable. The volume this
    // tape claims to be is discovered BELOW, from File 0 — a claim, not the
    // command's subject, and recording it in the contact's `volume_id`
    // would turn the tape's own assertion into the catalog's.
    //
    // Identify reads tape data (File 0), so it is a read-path contact and
    // takes the post-command reading (issue #320) — naming no volume, as
    // its contact names none.
    site.run(
        conn,
        None,
        // Its phases (issue #650 D5) name no catalog volume: drained (D3).
        Timings::Drain,
        |_| identify_contacted(conn, store, site.medium_serial()),
        &mut IdentifyFollow,
    )
}

/// How an identify contact closes: a contradiction is what the CLI turns
/// into a non-zero exit, so it is how this contact ENDED even though the
/// function returns `Ok` — the same split `volume_verify_with_store` makes
/// for a failed verify.
struct IdentifyFollow;

impl crate::tape::contact_runner::Follow<Identified> for IdentifyFollow {
    fn ending(&self, r: &Result<Identified>) -> Ending {
        match r {
            Ok(Identified {
                contradiction: Some(why),
                ..
            }) => Ending {
                outcome: contact::OUTCOME_FAILED,
                detail: Some(why.clone()),
            },
            _ => Ending::of(r),
        }
    }
}

/// [`volume_identify_corroborated`] minus the contact bookkeeping.
///
/// The catalog is asked about the tape ONCE by uuid ([`loaded::locate`]) and
/// that one answer yields both the note `identify` prints and the part of the
/// contradiction that is about the uuid ([`loaded::account`], issue #443);
/// the corroboration by label (the cartridge's serial, a label reused under a
/// new uuid) is the other part, unchanged. A tape the catalog knows under
/// another label used to print "wrong tape" as a note and exit 0.
fn identify_contacted(
    conn: &Connection,
    store: &mut dyn Store,
    medium_serial: Option<&str>,
) -> Result<Identified> {
    let text = volume_identify(store)?;
    let file0 = binding::file0_facts_from_text(&text);
    let account = loaded::account(&loaded::locate(conn, &file0)?, &file0);
    let by_label = corroborate_identified_by_label(conn, file0, medium_serial)?;
    // Both are about this tape contradicting the catalog; say both.
    let contradiction = match (by_label, account.contradiction) {
        (Some(label), Some(uuid)) => Some(format!("{label}\n{uuid}")),
        (one, other) => one.or(other),
    };
    // A note is the catalog's view of a tape it does not contradict.
    let catalog_note = if contradiction.is_none() {
        account.note
    } else {
        None
    };
    Ok(Identified {
        text,
        contradiction,
        catalog_note,
    })
}

/// The corroboration of what File 0 says against the catalog row it names BY
/// LABEL: `Some(why)` for a contradiction, `None` for agreement or absence.
///
/// The volume this tape says it is — not one named on the command line,
/// because `identify` takes no label. No File 0 label, or a label no row
/// matches, is an absence: nothing to corroborate, so nothing refused.
fn corroborate_identified_by_label(
    conn: &Connection,
    file0: binding::File0Facts,
    medium_serial: Option<&str>,
) -> Result<Option<String>> {
    let Some(label) = file0.label.clone() else {
        return Ok(None);
    };
    let volume_id: Option<i64> = queries::volume_id(conn, &label)?;
    let Some(volume_id) = volume_id else {
        return Ok(None);
    };
    let medium = binding::MediumFacts::new(medium_serial.map(str::to_string), file0);
    // `identify` REPORTS a contradiction, it does not withhold the answer.
    // Every other contact refuses, because every other contact is about to
    // act on the tape. This one exists to tell the operator what is loaded,
    // and it is what they run precisely WHEN the catalog and the shelf have
    // stopped agreeing — so swallowing File 0 here denies them the one fact
    // that resolves it. ADR-0004's advisory rule, and `catalog locate`'s
    // precedent of listing rows it disapproves of rather than hiding them.
    Ok(
        binding::corroborate_volume(conn, volume_id, &label, &medium)
            .err()
            .map(|e| e.to_string()),
    )
}

/// What `volume identify` found: the tape's own File 0 text, and whatever the
/// catalog says that contradicts it (issue #193).
///
/// Fields rather than a `Result` because they are not alternatives — a
/// contradicted tape still has an identity, and printing it is the whole job.
/// The caller prints `text` either way and treats `contradiction` as the exit
/// status, so a human sees the answer and a script can still detect the
/// disagreement.
#[derive(Debug)]
pub struct Identified {
    pub text: String,
    pub contradiction: Option<String>,
    /// What the catalog makes of a tape it does NOT contradict, for stderr:
    /// the volume it is, or that the catalog has not got it (a fact,
    /// reported, not an error — issue #435). `None` when the tape
    /// contradicts the catalog (the contradiction is the account then),
    /// and when File 0 names no uuid.
    pub catalog_note: Option<String>,
}

/// When a volume was last read back in full and by what (ADR-0012 item
/// 218): the newest PASSED full readback recorded for it, a write's full
/// confirm or an earlier `volume verify --full` alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastFullRead {
    /// `verification_sessions.started_at`, the date every staleness clock
    /// reads ([`crate::policy::evidence::full_readback_date`]).
    pub at: String,
    /// The command whose contact the readback ran in (`volume write`,
    /// `volume resume`, `volume verify`, ...), when one is recorded around
    /// it; `None` otherwise.
    pub by: Option<String>,
}

/// [`LastFullRead`] of volume `volume_id`, or `None` when no full readback
/// of it has passed. One statement: the readback, and the contact of the
/// volume open when it started.
pub(crate) fn last_full_read(conn: &Connection, volume_id: i64) -> Result<Option<LastFullRead>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {dated},
                        (SELECT c.operation FROM cartridge_contacts c
                          WHERE c.volume_id = vs.volume_id AND c.opened_at <= vs.started_at
                            AND (c.closed_at IS NULL OR c.closed_at >= vs.started_at)
                          ORDER BY c.id DESC LIMIT 1)
                   FROM verification_sessions vs
                  WHERE vs.volume_id = ?1 AND vs.verify_type = 'full' AND vs.outcome = 'passed'
                  ORDER BY {dated} DESC, vs.id DESC LIMIT 1",
                dated = crate::policy::evidence::full_readback_date("vs"),
            ),
            params![volume_id],
            |r| {
                Ok(LastFullRead {
                    at: r.get(0)?,
                    by: r.get(1)?,
                })
            },
        )
        .optional()?)
}

/// The line `volume verify` prints before it reads (ADR-0012 item 218,
/// OQ15): when the last full read of `label` was, and that it reads anyway.
/// It never asks.
pub fn last_full_read_line(label: &str, last: Option<&LastFullRead>, tier: Tier) -> String {
    let now = match tier {
        Tier::Integrity => "reading it in full again now",
        Tier::Navigable => "this quick verify reads only its map",
    };
    match last {
        Some(read) => {
            let by = read
                .by
                .as_deref()
                .map(|op| format!(" (by {op})"))
                .unwrap_or_default();
            format!(
                "volume \"{label}\": last full read {}{by}; {now}",
                crate::render::table_time(&read.at)
            )
        }
        None => {
            let now = match tier {
                Tier::Integrity => "reading it in full now",
                Tier::Navigable => now,
            };
            format!("volume \"{label}\": no full read recorded yet; {now}")
        }
    }
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    /// The `verification_sessions` row this verify wrote (issue #295).
    ///
    /// The session is created inside
    /// [`volume_verify_with_store`] and was not carried out of it, which is
    /// why `health_logs.session_id` — a column with a foreign key to that
    /// table since `001_initial.sql` — had no writer for the whole life of
    /// the project. `volume_verify` is the only caller that then collects
    /// drive health, so this is the one route by which the reading and the
    /// session that produced it can be joined.
    ///
    /// `None` only on a `VerifyReport` no verify produced (`Default`), never
    /// on a real one.
    pub session_id: Option<i64>,
    /// The `cartridge_contacts` row this verify opened (issue #296) — the
    /// same shape, and for the same reason, as `session_id` above.
    ///
    /// The contact is opened AND closed inside [`volume_verify_with_store`],
    /// and `volume_verify` collects drive health only after that, so without
    /// this field the reading could not name its contact
    /// (`health_logs.contact_id`, ADR-0013 §2) and the drive `sg_logs`
    /// identified could not be attached to it (`cartridge_contacts.drive_id`
    /// — NULL on every real row before this, which is what left "is it the
    /// drive or the tape?" unanswerable).
    ///
    /// `None` on a `Default` report, and on a real one only when the
    /// contact INSERT itself failed (an inert guard).
    pub contact_id: Option<i64>,
    pub checked: usize,
    pub passed: usize,
    pub failed: usize,
    /// Every disagreement the chain walk found, in walk order (issue #142).
    ///
    /// A superset of what reached `verification_results`: a mismatch at a
    /// metadata position has no `write_positions` cursor row to reference,
    /// so it is reportable here and not storable there. See
    /// [`record_verification_results`].
    pub mismatches: Vec<crate::store::Mismatch>,
    /// What this verify did to `volumes.observed_condition` (issue #234),
    /// and why.
    ///
    /// **Not `status`** — issue #242 moved quarantine to its own column and
    /// this doc said `status` until issue #266 caught it. The effect's field
    /// is `previous_condition`, and `volumes.status` is never written here;
    /// `--json`'s `previous_status`/`status_changed` are kept by the
    /// additive-key rule and honestly report a status that does not move.
    ///
    /// `Some` exactly when at least one mismatch PROVES the medium is bad
    /// (ADR-0012's 2026-09-17 amendment,
    /// [`crate::store::Evidence::medium_evidence`]) — so it is the report's
    /// answer to "is this tape bad, or could this drive just not read it
    /// today?", which the amendment requires be visible in both the human
    /// output and `--json`.
    ///
    /// `None` on a clean verify AND on a failed one whose every mismatch is
    /// a read or transport failure. The second case is a failure — `failed`
    /// is non-zero — that left the volume exactly as it was.
    ///
    /// It is also what `volume verify`'s exit code is keyed on (issue #356):
    /// `Some` exits `EXIT_VERIFY_MEDIUM_BAD` (2), a failure with `None`
    /// exits `EXIT_VERIFY_INCONCLUSIVE` (3) — see `cli::volume`'s
    /// `verify_exit_code`.
    pub quarantine: Option<QuarantineEffect>,
    /// What a clean FULL verify did to `volumes.observed_condition` — the
    /// inverse of [`VerifyReport::quarantine`] (ADR-0012's 2026-09-18
    /// amendment, issue #268).
    ///
    /// `Some` only when this verify found no mismatches at all, ran at
    /// [`Tier::Integrity`], AND the volume was quarantined beforehand — so
    /// it reports a real return to service and is `None` on the ordinary
    /// clean verify of a healthy volume, which must not look like an event.
    pub cleared: Option<ConditionCleared>,
    /// What a passing FULL verify did about the volume's write figures
    /// (ADR-0012 2026-10-07 item 33, issue #423): recorded the ones the
    /// write that sealed it left unrecorded, or withheld them because the
    /// tape and the catalog disagree. `None` on the ordinary verify of a
    /// volume whose figures were recorded, which changes nothing.
    pub figures: Option<super::figures::Figures>,
    /// Set when drive-health (`sg_logs`) collection was SKIPPED rather than
    /// attempted (issue #187): no backend resolves for the device verify was
    /// given, so there is no sg node to read. `None` means collection was
    /// attempted (it may still have failed silently, as it always could —
    /// this field is only about the "skipped, and said nothing" defect).
    /// Verify still runs and still verifies either way; this is advisory
    /// only, never a reason to fail the command.
    pub drive_health_note: Option<String>,
    /// The bytes this verify's readback read (issue #495), the denominator
    /// of its read-error rates ([`crate::tape::read_errors`]): every file
    /// the tape's front index sizes, block-padded, at or before the
    /// recorded `ended_after` on a short tape ([`readback_bytes`]).
    ///
    /// `None` on a quick verify (it reads no content file), and on a full
    /// one that continued an interrupted readback (issue #410): that contact
    /// read only the files the interrupted one had not, so the figure would
    /// overstate what it read and understate every rate.
    pub verify_bytes: Option<u64>,
    /// When the volume was last read back in full before this verify, and by
    /// what (ADR-0012 item 218): what `volume verify` says before it reads.
    /// `None` when no full readback had passed, and on a `Default` report.
    pub last_full_read: Option<LastFullRead>,
}

impl VerifyReport {
    /// Whether the seal and the catalog disagree about where the tape ended
    /// (#420, `volume-format-v3.md` §6 step 3): the report holds an
    /// [`crate::store::MismatchKind::EndedAfterDisagrees`]. The same test as
    /// [`crate::store::Evidence::ending_disagrees`], over the mismatches the
    /// report carries.
    pub fn ending_disagrees(&self) -> bool {
        self.mismatches
            .iter()
            .any(|m| m.kind == crate::store::MismatchKind::EndedAfterDisagrees)
    }

    /// Whether mismatch `m` of this report is evidence the medium is bad,
    /// as the verify's verdict counted it
    /// ([`crate::store::Evidence::medium_evidence`]): its kind proves it,
    /// and the seal and the catalog agree about where the tape ended. When
    /// they disagree no mismatch is medium evidence — the walk read under
    /// the catalog's ending, and the verify is inconclusive (#420) — so a
    /// line never says "proves the medium is bad" on a verify that
    /// quarantined nothing.
    pub fn proves_medium_bad(&self, m: &crate::store::Mismatch) -> bool {
        !self.ending_disagrees() && m.kind.proves_medium_bad()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use super::super::layout;
    use super::super::test_support::{
        contact_rows, direct_hash, fake_store, fw_put_file, loaded_fixture, mem_store_v2_tape,
        seed_one_slice_fixture, site, volume_condition, volume_events, volume_status, FW_BS,
        MEM_TAPE_UUID, TEST_DEVICE,
    };
    use crate::store::{MemStore, MismatchKind, TapeStore};
    use crate::tape::contact::Medium;

    // --- volume_identify (Store seam, C7) -----------------------------------

    #[test]
    fn volume_identify_reads_file_0_and_trims_padding() {
        let params = layout::File0Params {
            label: "IDTEST",
            uuid: "22222222-2222-2222-2222-222222222222",
            media_type: "LTO-6",
            tapectl_version: "0.2.0",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: 6,
            mam_manufacturer: "IBM",
            mam_serial: "SERIAL1",
            mam_length: 1,
            mam_loads: 1,
            created_at: "2026-09-11T00:00:00Z",
            cartridge_identity_source: None,
        };
        let thunk_text = layout::generate_file0(&params);

        // Block size smaller than the thunk text so the store genuinely
        // pads position 0 to a block boundary — proving trim_end_matches
        // strips real padding, not a no-op on an already-aligned buffer.
        let mut store = MemStore::new(64);
        store
            .execute(&mut thunk_text.as_bytes(), thunk_text.len() as u64, false)
            .unwrap();

        let id = volume_identify(&mut store).unwrap();
        assert!(id.contains("IDTEST"), "id thunk missing label: {id}");
        assert!(!id.ends_with('\0'), "block padding must be trimmed: {id:?}");
    }

    fn verification_result_rows(conn: &Connection) -> Vec<(String, String, String)> {
        conn.prepare(
            "SELECT wp.position, vr.result, COALESCE(vr.notes, '')
             FROM verification_results vr
             JOIN write_positions wp ON wp.id = vr.write_position_id
             ORDER BY vr.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    /// ADR-0012 item 218: `volume verify` says when the last full read of
    /// the volume was, then reads anyway. The first verify of a volume has
    /// none to name; the second names the first, and the command it ran
    /// under. Both read in full: neither asks.
    #[test]
    fn a_verify_names_the_last_full_read_before_it_and_reads_anyway() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-LAST", "vr-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-LAST'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let verify = |conn: &Connection| {
            let mut store = mem_store_v2_tape("VR-LAST", &good, &good);
            volume_verify_with_store(
                conn,
                &mut store,
                "VR-LAST",
                volume_id,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap()
        };

        let first = verify(&conn);
        assert_eq!(first.failed, 0, "{:?}", first.mismatches);
        assert_eq!(
            first.last_full_read, None,
            "nothing was read in full before it"
        );

        let second = verify(&conn);
        assert_eq!(second.failed, 0, "it read anyway");
        let last = second
            .last_full_read
            .expect("the first verify is the last full read");
        assert_eq!(last.by.as_deref(), Some("volume verify"));
        let started: String = conn
            .query_row(
                "SELECT started_at FROM verification_sessions WHERE outcome = 'passed'
                  ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(last.at, started);
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(sessions, 2, "both verifies read and recorded");
    }

    /// The line item 218's verify prints, with and without an earlier full
    /// read, and a write's full confirm named as one: the readback that ran
    /// inside a `volume write` contact.
    #[test]
    fn the_last_full_read_line_names_when_and_by_what() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('L8-0001', 'lto', 'p', 10485760, 'sealed');
             INSERT INTO cartridge_contacts (volume_id, operation, device, opened_at, closed_at)
                 VALUES (1, 'volume write', '/dev/nst0', '2026-11-04 03:00:00',
                         '2026-11-04 04:30:00');
             INSERT INTO verification_sessions (volume_id, started_at, verify_type, outcome)
                 VALUES (1, '2026-11-04 04:00:12', 'quick', 'passed'),
                        (1, '2026-11-04 04:00:00', 'full', 'failed');",
        )
        .unwrap();
        assert_eq!(
            last_full_read(&conn, 1).unwrap(),
            None,
            "a quick readback and a failed full one are no full read"
        );
        assert_eq!(
            last_full_read_line("L8-0001", None, Tier::Integrity),
            "volume \"L8-0001\": no full read recorded yet; reading it in full now"
        );
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, started_at, verify_type, outcome)
             VALUES (1, '2026-11-04 04:01:00', 'full', 'passed')",
            [],
        )
        .unwrap();
        let last = last_full_read(&conn, 1)
            .unwrap()
            .expect("the write's full confirm");
        assert_eq!(
            last,
            LastFullRead {
                at: "2026-11-04 04:01:00".into(),
                by: Some("volume write".into()),
            }
        );
        assert_eq!(
            last_full_read_line("L8-0001", Some(&last), Tier::Integrity),
            "volume \"L8-0001\": last full read 2026-11-04 04:01 UTC (by volume write); \
             reading it in full again now"
        );
        assert_eq!(
            last_full_read_line("L8-0001", Some(&last), Tier::Navigable),
            "volume \"L8-0001\": last full read 2026-11-04 04:01 UTC (by volume write); \
             this quick verify reads only its map"
        );
    }

    /// THE test for issue #142: a deliberately corrupted slice produces
    /// EXACTLY ONE `verification_results` row, and that row names the
    /// position that failed.
    ///
    /// Before this, `verification_sessions` recorded `slices_failed = 1` and
    /// the table that exists to say WHICH had been empty since
    /// `001_initial.sql`.
    #[test]
    fn a_corrupted_slice_writes_exactly_one_verification_result_naming_its_position() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        let rotted = b"the bytes the tape actually holds!! ".repeat(4);
        assert_eq!(good.len(), rotted.len(), "same length: a HASH change only");

        seed_one_slice_fixture(
            &conn,
            "VR-CORRUPT",
            "vr-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'VR-CORRUPT'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        let mut store = mem_store_v2_tape("VR-CORRUPT", &good, &rotted);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-CORRUPT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.mismatches[0].position, 4);

        let rows = verification_result_rows(&conn);
        assert_eq!(rows.len(), 1, "expected exactly one recorded row: {rows:?}");
        assert_eq!(rows[0].0, "4", "the row must name the failing position");
        assert_eq!(rows[0].1, "failed_checksum");
        assert!(
            rows[0].2.contains("content_hash_mismatch"),
            "notes must carry the true MismatchKind: {}",
            rows[0].2
        );

        // The hash columns are genuinely hashes for this kind.
        let (expected, actual): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT expected_sha256, actual_sha256 FROM verification_results",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(expected.as_deref(), Some(direct_hash(&good).as_str()));
        assert_eq!(actual.as_deref(), Some(direct_hash(&rotted).as_str()));

        // And the session aggregate still agrees with the detail.
        let failed: i64 = conn
            .query_row("SELECT slices_failed FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(failed, 1);
    }

    /// Review 15 #44 (SC1-1, B4b-3): a verify counts tape files. One bad
    /// slice of a whole tape is one failed and every other file passed, in
    /// the report and in the session row alike (the row said 0 passed for
    /// any mismatch, so `volume info` read "0/N" beside the report's N-1).
    #[test]
    fn one_bad_slice_is_one_failed_file_and_the_rest_passed_in_report_and_row() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        let rotted = b"the bytes the tape actually holds!! ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "VR-COUNT",
            "vc-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-COUNT'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut store = mem_store_v2_tape("VR-COUNT", &good, &rotted);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-COUNT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!(
            report.checked, 6,
            "File 0 to the seal: {:?}",
            report.mismatches
        );
        assert_eq!((report.passed, report.failed), (5, 1));
        let row: (i64, i64, i64) = conn
            .query_row(
                "SELECT slices_checked, slices_passed, slices_failed FROM verification_sessions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (6, 5, 1), "the row says what the report says");

        // Positive control: a clean tape passes every file it checked.
        let conn = crate::db::open_memory().unwrap();
        seed_one_slice_fixture(
            &conn,
            "VR-CLEAN",
            "vc-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-CLEAN'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut store = mem_store_v2_tape("VR-CLEAN", &good, &good);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-CLEAN",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!((report.checked, report.passed, report.failed), (6, 6, 0));
    }

    /// Review 15 #3 (B1-1): a mismatch at a position the tape never held is
    /// not recorded against the planned slice whose `pending` row sits
    /// there. On a short seal at K+1 that row is a set the seal withdrew; a
    /// `SealUnreadable` there must not become that slice's `failed_read`,
    /// or the passing re-confirm's DELETE of the withdrawn set's positions
    /// breaks `verification_results`' foreign key and the seal can never
    /// commit. A mismatch at a `written` position is still recorded.
    #[test]
    fn a_mismatch_at_a_pending_position_is_not_recorded_and_the_set_can_be_withdrawn() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"slice bytes written before the warning. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "VR-SHORT",
            "vs-unit",
            4,
            &good,
            "interrupted",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-SHORT'", [], |r| {
                r.get(0)
            })
            .unwrap();
        // A second set, planned at K+1 = 5 and never written: `pending`.
        let unit_id: i64 = conn
            .query_row("SELECT id FROM units WHERE name = 'vs-unit'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 2, 'staged', '/tmp', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snap = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap],
        )
        .unwrap();
        let ss = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices
                (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, 1, 10, 10, 'aa', 'aa')",
            params![ss],
        )
        .unwrap();
        let slice = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'interrupted')",
            params![ss, snap, volume_id],
        )
        .unwrap();
        let withdrawn = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
             VALUES (?1, ?2, '5', 'pending')",
            params![withdrawn, slice],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'failed')",
            params![volume_id],
        )
        .unwrap();
        let session = conn.last_insert_rowid();

        let evidence = crate::store::Evidence {
            tier: Tier::Integrity,
            files_checked: 5,
            files_passed: 0,
            mismatches: vec![
                crate::store::Mismatch {
                    position: 4,
                    kind: MismatchKind::ContentHashMismatch,
                    expected: "aa".into(),
                    actual: "bb".into(),
                },
                crate::store::Mismatch {
                    position: 5,
                    kind: MismatchKind::SealUnreadable,
                    expected: "a seal".into(),
                    actual: "a read error".into(),
                },
            ],
        };
        let recorded = record_verification_results(&conn, session, volume_id, &evidence).unwrap();
        assert_eq!(
            recorded,
            1,
            "only the written position: {:?}",
            verification_result_rows(&conn)
        );
        assert_eq!(verification_result_rows(&conn)[0].0, "4");

        // The passing re-confirm's split withdraws the set: its DELETE holds.
        conn.execute(
            "DELETE FROM write_positions WHERE write_id = ?1",
            params![withdrawn],
        )
        .expect("the withdrawn set's positions carry no verification result");
    }

    /// Issue #389: a full `volume verify` is two rewinds — the open's, and
    /// one after the seal marker — whatever the file count. File 0 (the
    /// contact check) and File 3 (the map verify reconstructs its Layout
    /// from) are read forward from the open, the seal marker forward from
    /// there, and the integrity pass is one forward sweep from BOT. Driven
    /// through the real `volume_verify_with_store` over a `TapeStore` on the
    /// in-memory tape.
    #[test]
    fn a_full_verify_rewinds_twice_and_reads_forward() {
        use crate::tape::fake::{FakeTape, Op};

        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-FWD", "vf-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-FWD'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mem = mem_store_v2_tape("VR-FWD", &good, &good);
        let fake = FakeTape::with_files(mem.files.clone(), 4096);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();

        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-FWD",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);

        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,      // the open
                Op::ReadHead(0), // the contact check (bounded, issue #400)
                Op::Space(2),    // forward to File 3
                Op::ReadHead(3), // the front index (bounded, issue #400)
                Op::Space(1),    // forward to the seal marker
                Op::Read(5),
                Op::Rewind, // the one rewind of the integrity pass
                Op::Read(0),
                Op::Read(1),
                Op::Read(2),
                Op::Read(3),
                Op::Read(4),
            ]
        );
    }

    // ── #420: `volume verify` of a short-sealed tape (`volume-format-v3.md`
    // §5.1 R1, §6) ──

    /// A short-sealed v2 tape: File 0 planning 8 files, 1, 2, File 3
    /// planning data slices at 4, 5 and 6 and the seal at 7; the slices at 4
    /// and 5 on the tape; then, at 6, a short seal stating `ended_after =
    /// seal_states` over File 3's entries 0 to it, and nothing after it.
    /// `seal_states = 5` is the tape a 1.6.0 writer leaves.
    fn mem_store_short_tape(label: &str, seal_states: u32) -> MemStore {
        mem_store_short_tape_with(label, seal_states, |_| {})
    }

    /// [`mem_store_short_tape`], File 3's bytes edited by `file3` before
    /// they are sized, hashed and bound by the seal.
    fn mem_store_short_tape_with(
        label: &str,
        seal_states: u32,
        file3: impl FnOnce(&mut Vec<u8>),
    ) -> MemStore {
        const BS: usize = 4096;
        let id_thunk = layout::generate_file0(&layout::File0Params {
            label,
            uuid: MEM_TAPE_UUID,
            media_type: "LTO-6",
            tapectl_version: "0.0.0-test",
            nominal_capacity: 2_500_000_000_000,
            mam_capacity: 2_400_000_000_000,
            total_files: 8,
            mam_manufacturer: "TESTCO",
            mam_serial: "",
            mam_length: 846,
            mam_loads: 1,
            created_at: "2026-10-20T00:00:00Z",
            cartridge_identity_source: None,
        })
        .into_bytes();
        let mut on_tape: Vec<Vec<u8>> = vec![
            id_thunk,
            b"SYSTEM GUIDE\n".to_vec(),
            b"#!/bin/sh\n".to_vec(),
        ];
        let slices: Vec<Vec<u8>> = (0..3u8).map(|i| vec![b'a' + i; 3000]).collect();
        let kinds = ["id_thunk", "system_guide", "restore_sh"];
        let mut files: Vec<layout::FrontIndexFile> = on_tape
            .iter()
            .enumerate()
            .map(|(i, f)| layout::FrontIndexFile {
                position: i as i32,
                type_label: kinds[i],
                size_bytes: Some(f.len() as u64),
                sha256_encrypted: Some(direct_hash(f)),
            })
            .collect();
        files.push(layout::FrontIndexFile {
            position: 3,
            type_label: "front_index",
            size_bytes: None,
            sha256_encrypted: None,
        });
        for (i, s) in slices.iter().enumerate() {
            files.push(layout::FrontIndexFile {
                position: 4 + i as i32,
                type_label: "data_slice",
                size_bytes: Some(s.len() as u64),
                sha256_encrypted: Some(direct_hash(s)),
            });
        }
        files.push(layout::FrontIndexFile {
            position: 7,
            type_label: "seal_marker",
            size_bytes: None,
            sha256_encrypted: None,
        });
        let mut fi_bytes = layout::generate_front_index(label, &files).into_bytes();
        file3(&mut fi_bytes);
        files[3].size_bytes = Some(fi_bytes.len() as u64);
        files[3].sha256_encrypted = Some(direct_hash(&fi_bytes));
        let seal = layout::generate_short_seal_marker(
            label,
            seal_states as i32,
            &direct_hash(&fi_bytes),
            &files[..=seal_states as usize],
        )
        .into_bytes();
        on_tape.push(fi_bytes);
        on_tape.extend(slices.into_iter().take(2));
        on_tape.push(seal);

        let mut store = MemStore::new(BS);
        for bytes in on_tape {
            store
                .execute(&mut Cursor::new(bytes.clone()), bytes.len() as u64, false)
                .unwrap();
        }
        store
    }

    /// A catalog row for a short-sealed volume `label`, its `ended_after`
    /// as given.
    fn seed_short_volume(conn: &Connection, label: &str, ended_after: Option<i64>) -> i64 {
        seed_one_slice_fixture(
            conn,
            label,
            "short-unit",
            4,
            &[b'a'; 3000],
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed', ended_after = ?2 WHERE label = ?1",
            params![label, ended_after],
        )
        .unwrap();
        conn.query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A short-sealed tape verifies `passed` under both tiers: the walk
    /// takes `ended_after` from `volumes.ended_after`, reads the seal at
    /// K+1, and reports no position after K as unreadable. The positive
    /// control is the next test: the same tape with the catalog saying full.
    #[test]
    fn a_short_sealed_tape_verifies_passed_under_both_tiers() {
        for (tier, checked) in [(Tier::Integrity, 7), (Tier::Navigable, 2)] {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_short_volume(&conn, "VR-SHORT", Some(5));
            let mut store = mem_store_short_tape("VR-SHORT", 5);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VR-SHORT",
                volume_id,
                4096,
                tier,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert!(
                report.mismatches.is_empty(),
                "{tier:?}: {:?}",
                report.mismatches
            );
            assert_eq!(report.failed, 0);
            // Seal + File 3, and at the full tier Files 0-2 and the slices
            // at 4 and 5.
            assert_eq!(report.checked, checked, "{tier:?}");
            let outcome: String = conn
                .query_row("SELECT outcome FROM verification_sessions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(outcome, "passed");
        }
    }

    /// Backlog P1 (PR #668's preserved latent issues): verify sizes a File 3
    /// that parses by its bytes (`FrontIndex::true_bytes`), as its damaged
    /// arms and every reader of the tape map do, not by the length of its
    /// lossy text. A File 3 holding a byte that is not UTF-8 in its human
    /// header (above `[index]`, which the parser skips) still parses, and
    /// its seal binds those bytes: the tape verifies clean. Measured by its
    /// lossy text, that byte is three, so the walk hashed File 3 with two
    /// bytes of block padding and found it diverging from the seal.
    #[test]
    fn a_file3_with_a_byte_that_is_not_utf8_is_measured_by_its_bytes() {
        for tier in [Tier::Integrity, Tier::Navigable] {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_short_volume(&conn, "VR-UTF8", Some(5));
            let mut store = mem_store_short_tape_with("VR-UTF8", 5, |fi| {
                let at = fi.windows(7).position(|w| w == b"Volume:").unwrap();
                fi[at] = 0xFF;
                assert!(std::str::from_utf8(fi).is_err(), "premise: not UTF-8");
            });
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VR-UTF8",
                volume_id,
                4096,
                tier,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert!(
                report.mismatches.is_empty(),
                "{tier:?}: {:?}",
                report.mismatches
            );
            assert_eq!(report.failed, 0, "{tier:?}");
        }
    }

    /// The catalog and the tape disagree about where the tape ended: a seal
    /// stating another `ended_after` (`ended_after_disagrees`), or a catalog
    /// that records the volume full over a tape that sealed short (no seal
    /// at the planned position). Both are inconclusive (`volume verify`
    /// exits 3: a failure with no quarantine), never a quarantine.
    #[test]
    fn a_short_tape_the_catalog_disagrees_with_is_inconclusive_not_quarantined() {
        for (catalog, seal_states, at, kind) in [
            (Some(5), 4, 6, MismatchKind::EndedAfterDisagrees),
            (None, 5, 7, MismatchKind::SealUnreadable),
        ] {
            for tier in [Tier::Integrity, Tier::Navigable] {
                let conn = crate::db::open_memory().unwrap();
                let volume_id = seed_short_volume(&conn, "VR-SHORTX", catalog);
                let mut store = mem_store_short_tape("VR-SHORTX", seal_states);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "VR-SHORTX",
                    volume_id,
                    4096,
                    tier,
                    site(Operation::VolumeVerify),
                )
                .unwrap();
                let found: Vec<(u32, MismatchKind)> = report
                    .mismatches
                    .iter()
                    .map(|m| (m.position, m.kind))
                    .collect();
                assert_eq!(found, [(at, kind)], "{catalog:?} {tier:?}");
                assert!(report.failed > 0 && report.quarantine.is_none());
                assert_eq!(volume_condition(&conn, "VR-SHORTX"), "ok");
            }
        }
    }

    /// A wrong slice between the seal's own `ended_after + 1` and the
    /// catalog's K is reported but never quarantines while the seal and the
    /// catalog disagree (#420, §5: "inconclusive, never a quarantine";
    /// `Evidence::medium_evidence`). The control: the same wrong slice under
    /// a seal that agrees quarantines, through the same seam.
    #[test]
    fn a_disagreeing_seal_withholds_the_quarantine_but_reports_the_wrong_slice() {
        for (seal_states, quarantines) in [(4, false), (5, true)] {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_short_volume(&conn, "VR-SHORTQ", Some(5));
            let mut store = mem_store_short_tape("VR-SHORTQ", seal_states);
            store.files[5][10] ^= 0xFF;
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VR-SHORTQ",
                volume_id,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            let found: Vec<(u32, MismatchKind)> = report
                .mismatches
                .iter()
                .map(|m| (m.position, m.kind))
                .collect();
            if quarantines {
                assert_eq!(found, [(5, MismatchKind::ContentHashMismatch)]);
                assert!(report.quarantine.is_some(), "positive control");
                assert_eq!(volume_condition(&conn, "VR-SHORTQ"), "quarantined");
            } else {
                assert_eq!(
                    found,
                    [
                        (6, MismatchKind::EndedAfterDisagrees),
                        (5, MismatchKind::ContentHashMismatch),
                    ],
                    "every finding is reported"
                );
                assert!(report.failed > 0 && report.quarantine.is_none());
                assert_eq!(volume_condition(&conn, "VR-SHORTQ"), "ok");
            }
        }
    }

    /// A store that has a signal arrive as it reads File 3 for the
    /// `nth` time (issue #410's tests: verify reads it once to rebuild its
    /// Layout and once more in the chain walk).
    struct SignalOnFrontIndex {
        inner: TapeStore,
        nth: u32,
        seen: u32,
    }

    impl Store for SignalOnFrontIndex {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn std::io::Write) -> Result<u64> {
            let r = self.inner.read_file(position, sink);
            if position == 3 {
                self.seen += 1;
                if self.seen == self.nth {
                    crate::signal::interrupt_this_thread(true);
                }
            }
            r
        }
    }

    fn checkpointed_positions(conn: &Connection, session_id: i64) -> Vec<u32> {
        conn.prepare(
            "SELECT position FROM readback_checkpoints WHERE session_id = ?1 ORDER BY position",
        )
        .unwrap()
        .query_map(params![session_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    /// Issue #410 for `volume verify`: a full verify continues an
    /// interrupted full readback of the volume, keeps its own checkpoints as
    /// it goes, and a verify stopped part-way leaves its session `aborted`
    /// with what it had — so a chain of interruptions accumulates, and the
    /// last verify reads only what none of them read back clean (besides
    /// File 0, File 3 and the seal, read on every contact).
    #[test]
    fn a_full_verify_continues_an_interrupted_readback_and_can_itself_be_continued() {
        use crate::tape::fake::{FakeTape, Op};

        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-CONT", "vc-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-CONT'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mem = mem_store_v2_tape("VR-CONT", &good, &good);

        // An earlier full readback (a write's confirm, say) stopped after
        // Files 0-2: its checkpoints, against this tape's front index.
        let fi_text = String::from_utf8_lossy(&mem.files[3]).to_string();
        let fi_true = fi_text.trim_end_matches('\0');
        let fi_hash = direct_hash(fi_true.as_bytes());
        let claims = format::parse_front_index(fi_true).unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![volume_id],
        )
        .unwrap();
        let first = conn.last_insert_rowid();
        for p in [0u32, 1, 2] {
            let claim = claims.iter().find(|c| c.position == p as i32).unwrap();
            conn.execute(
                "INSERT INTO readback_checkpoints
                     (session_id, position, sha256, front_index_sha256, checked_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-01-01 00:00:00')",
                params![
                    first,
                    p,
                    claim.sha256_encrypted.as_deref().unwrap(),
                    fi_hash
                ],
            )
            .unwrap();
        }

        // A verify, stopped before it reads the slice (the signal lands as
        // the chain walk reads File 3).
        let fake = FakeTape::with_files(mem.files.clone(), 4096);
        let mut stopping = SignalOnFrontIndex {
            inner: crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap(),
            nth: 2,
            seen: 0,
        };
        let r = volume_verify_with_store(
            &conn,
            &mut stopping,
            "VR-CONT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        );
        crate::signal::interrupt_this_thread(false);
        assert!(
            matches!(r, Err(TapectlError::Interrupted(_))),
            "the verify stops on the signal: {:?}",
            r.err()
        );
        let (second, outcome): (i64, String) = conn
            .query_row(
                "SELECT id, outcome FROM verification_sessions ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_ne!(second, first);
        assert_eq!(outcome, "aborted", "a stopped verify concludes nothing");
        assert_eq!(
            checkpointed_positions(&conn, second),
            vec![0, 1, 2],
            "what it skipped on the first one's word, recorded again"
        );
        let walked: Vec<Op> = fake.ops();
        for p in [1, 2] {
            assert!(
                !walked.contains(&Op::Read(p)),
                "file {p} re-read: {walked:?}"
            );
        }

        // The next full verify reads the slice and nothing else of the
        // front zone but File 0's contact check and File 3.
        let fake = FakeTape::with_files(mem.files.clone(), 4096);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-CONT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.checked, 6, "the count an uninterrupted verify gives");
        let reads: Vec<u32> = fake
            .ops()
            .into_iter()
            .filter_map(|op| match op {
                // File 0 and File 3 are bounded reads, `ReadHead` (#400).
                Op::Read(p) | Op::ReadHead(p) => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(reads, vec![0, 3, 5, 3, 4]);
        let third = report.session_id.unwrap();
        assert_eq!(checkpointed_positions(&conn, third), vec![0, 1, 2, 4]);
        // A checkpoint dates the READ: what was skipped keeps the time the
        // first readback read it, down the chain; the slice is read now.
        let read_at: Vec<(u32, String)> = conn
            .prepare(
                "SELECT position, checked_at FROM readback_checkpoints
                 WHERE session_id = ?1 ORDER BY position",
            )
            .unwrap()
            .query_map(params![third], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (p, at) in &read_at {
            if *p == 4 {
                assert_ne!(
                    at, "2026-01-01 00:00:00",
                    "the slice was read by this verify"
                );
            } else {
                assert_eq!(at, "2026-01-01 00:00:00", "file {p} keeps its read time");
            }
        }
        let outcome: String = conn
            .query_row(
                "SELECT outcome FROM verification_sessions WHERE id = ?1",
                params![third],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome, "passed");
        // ADR-0012 2026-10-07 item 1: the verify that concluded is dated from
        // the oldest read it carried (the first readback's), so freshness
        // never overstates when the tape was read.
        let started_at: String = conn
            .query_row(
                "SELECT started_at FROM verification_sessions WHERE id = ?1",
                params![third],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(started_at, "2026-01-01 00:00:00");
        // ADR-0012 2026-10-06 item 24: three runs between them read the
        // whole tape back clean, so the write on it was fully read back.
        let verified: bool = conn
            .query_row(
                "SELECT write_verified FROM writes WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            verified,
            "a continued full verify that passes marks the write"
        );
    }

    /// RV3-2 (#633): a `cartridge erase` that began and was not recorded
    /// keeps a retired volume out until a full verify, started after it, has
    /// passed, and the refusal names that verify. The verify is run as named
    /// with a full readback from BEFORE the erase left interrupted: it does
    /// not continue that one (whose reads say nothing of the tape since), so
    /// it is dated after the erase, and the volume comes back.
    #[test]
    fn the_verify_an_unrecorded_erase_asks_for_lets_the_volume_return_the_first_time() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-LOOP", "vl-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-LOOP'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut mem = mem_store_v2_tape("VR-LOOP", &good, &good);
        let fi_text = String::from_utf8_lossy(&mem.files[3]).to_string();
        let fi_true = fi_text.trim_end_matches('\0');
        let claims = format::parse_front_index(fi_true).unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, started_at, verify_type, outcome)
             VALUES (?1, datetime('now', '-1 hour'), 'full', 'aborted')",
            params![volume_id],
        )
        .unwrap();
        let interrupted = conn.last_insert_rowid();
        for p in [0u32, 1, 2] {
            let claim = claims.iter().find(|c| c.position == p as i32).unwrap();
            conn.execute(
                "INSERT INTO readback_checkpoints
                     (session_id, position, sha256, front_index_sha256, checked_at)
                 VALUES (?1, ?2, ?3, ?4, datetime('now', '-1 hour'))",
                params![
                    interrupted,
                    p,
                    claim.sha256_encrypted.as_deref().unwrap(),
                    direct_hash(fi_true.as_bytes())
                ],
            )
            .unwrap();
        }
        // The volume on its cartridge, retired; then the erase that stopped.
        conn.execute_batch(
            "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, status)
                 VALUES (90, 'BC-LOOP', 'LTO-6', 2500000000000, 'pending_erase');
             UPDATE volumes SET status = 'retired' WHERE label = 'VR-LOOP';",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (90, ?1)",
            params![volume_id],
        )
        .unwrap();
        crate::db::events::log_field_change(
            &conn,
            "volume",
            volume_id,
            "VR-LOOP",
            "retired",
            "status",
            Some("sealed"),
            "retired",
            None,
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO cartridge_contacts
                 (id, cartridge_id, operation, device, closed_at, outcome)
                 VALUES (91, 90, 'cartridge erase', '/dev/nst-test', datetime('now'), 'failed');
             INSERT INTO mam_journal
                 (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
                 VALUES (91, '/dev/sg-test', 'cartridge erase', 'cartridge_erase_recheck',
                         1, '[]', 'test');",
        )
        .unwrap();
        let unretire = || {
            crate::cli::volume::volume_unretire(&conn, "VR-LOOP", crate::cli::Globals::default())
        };
        let err = unretire().expect_err("the erase is unanswered").to_string();
        assert!(err.contains("`tapectl volume verify VR-LOOP`"), "{err}");

        let report = volume_verify_with_store(
            &conn,
            &mut mem,
            "VR-LOOP",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!(report.failed, 0, "{:?}", report.mismatches);
        unretire().expect("the verify the refusal named has passed");
        let status: String = conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "sealed");
    }

    /// A site on `config`, for a test whose answer depends on one.
    fn site_with_config(operation: Operation, config: &Config) -> ContactSite<'_> {
        ContactSite::new(config, operation, TEST_DEVICE, Medium::NoBackend)
    }

    /// An earlier full readback of volume `label` stopped after Files 0-2,
    /// `age_days` ago; `configure` sets up the catalog (an archive set's
    /// verify interval) and `config` carries `[defaults]`'s. Then a full
    /// `volume verify` runs. Returns the catalog, the new session's id and
    /// the tape operations it performed.
    fn full_verify_after_an_interrupted_readback(
        label: &str,
        age_days: u32,
        configure: impl FnOnce(&Connection),
        config: &Config,
    ) -> (Connection, i64, Vec<crate::tape::fake::Op>) {
        use crate::tape::fake::FakeTape;

        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, label, "vo-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
                r.get(0)
            })
            .unwrap();
        configure(&conn);
        let mem = mem_store_v2_tape(label, &good, &good);

        let fi_text = String::from_utf8_lossy(&mem.files[3]).to_string();
        let fi_true = fi_text.trim_end_matches('\0');
        let fi_hash = direct_hash(fi_true.as_bytes());
        let claims = format::parse_front_index(fi_true).unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![volume_id],
        )
        .unwrap();
        let first = conn.last_insert_rowid();
        for p in [0u32, 1, 2] {
            let claim = claims.iter().find(|c| c.position == p as i32).unwrap();
            conn.execute(
                "INSERT INTO readback_checkpoints
                     (session_id, position, sha256, front_index_sha256, checked_at)
                 VALUES (?1, ?2, ?3, ?4, datetime('now', ?5))",
                params![
                    first,
                    p,
                    claim.sha256_encrypted.as_deref().unwrap(),
                    fi_hash,
                    format!("-{age_days} days"),
                ],
            )
            .unwrap();
        }

        let fake = FakeTape::with_files(mem.files.clone(), 4096);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            label,
            volume_id,
            4096,
            Tier::Integrity,
            site_with_config(Operation::VolumeVerify, config),
        )
        .unwrap();
        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);
        (conn, report.session_id.unwrap(), fake.ops())
    }

    /// The full verify above read Files 1 and 2 again, was dated from its
    /// own start, and carries no read from the old readback.
    fn assert_read_everything_again(
        conn: &Connection,
        session: i64,
        walked: &[crate::tape::fake::Op],
    ) {
        use crate::tape::fake::Op;
        for p in [1, 2] {
            assert!(
                walked.contains(&Op::Read(p)),
                "file {p} must be read again: {walked:?}"
            );
        }
        let (started_at, stale): (String, i64) = conn
            .query_row(
                "SELECT started_at,
                        (SELECT COUNT(*) FROM readback_checkpoints
                          WHERE session_id = ?1 AND checked_at < datetime('now', '-1 day'))
                   FROM verification_sessions WHERE id = ?1",
                params![session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stale, 0, "no read from the old readback is carried");
        let recent: bool = conn
            .query_row(
                "SELECT ?1 >= datetime('now', '-1 hour')",
                params![started_at],
                |r| r.get(0),
            )
            .unwrap();
        assert!(recent, "dated from its own start: {started_at}");
    }

    /// ADR-0012 2026-10-07 item 1: an interrupted readback whose oldest
    /// checkpoint is older than the volume's resolved `verify_interval_days`
    /// is not continued — the next full verify reads every file again, and
    /// is dated from its own start.
    #[test]
    fn a_full_verify_reads_everything_again_when_the_interrupted_readback_is_older_than_the_interval(
    ) {
        let config = Config::default();
        let (conn, session, walked) = full_verify_after_an_interrupted_readback(
            "VR-OLD",
            31,
            |conn| {
                conn.execute(
                    "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('monthly', 30)",
                    [],
                )
                .unwrap();
                conn.execute(
                    "UPDATE units SET archive_set_id = ?1 WHERE name = 'vo-unit'",
                    params![conn.last_insert_rowid()],
                )
                .unwrap();
            },
            &config,
        );
        assert_read_everything_again(&conn, session, &walked);
    }

    /// Issue #453: the interval a home sets only in `[defaults]` bounds a
    /// continued readback too. With no archive set at all and
    /// `verify_interval_days = 30` there, a readback whose oldest read is 31
    /// days old is refused as `audit` would call it overdue — it used to be
    /// continued, because the gate read archive sets alone.
    #[test]
    fn a_full_verify_honours_the_defaults_interval_on_a_home_with_no_archive_sets() {
        let mut config = Config::default();
        config.defaults.verify_interval_days = 30;
        let (conn, session, walked) =
            full_verify_after_an_interrupted_readback("VR-DEF", 31, |_| {}, &config);
        assert_read_everything_again(&conn, session, &walked);
    }

    /// The controls for the two above: a readback inside the interval IS
    /// continued (so the gate is what made the difference, not the fixture),
    /// and a home that sets no interval anywhere is held to the code default
    /// of 365 days (ADR-0012 item 75): a readback 300 days old is continued,
    /// one 400 days old is read again.
    #[test]
    fn a_full_verify_continues_a_readback_inside_the_interval_and_not_past_the_default() {
        use crate::tape::fake::Op;
        let mut config = Config::default();
        config.defaults.verify_interval_days = 30;
        let (_, _, walked) = full_verify_after_an_interrupted_readback("VR-IN", 1, |_| {}, &config);
        assert!(
            !walked.contains(&Op::Read(1)) && !walked.contains(&Op::Read(2)),
            "inside the interval it is continued: {walked:?}"
        );

        let none = Config::default();
        assert_eq!(none.defaults.verify_interval_days, 365);
        let (_, _, walked) =
            full_verify_after_an_interrupted_readback("VR-DEFIN", 300, |_| {}, &none);
        assert!(
            !walked.contains(&Op::Read(1)) && !walked.contains(&Op::Read(2)),
            "inside the code default of 365 days it is continued: {walked:?}"
        );
        let (conn, session, walked) =
            full_verify_after_an_interrupted_readback("VR-DEFOUT", 400, |_| {}, &none);
        assert_read_everything_again(&conn, session, &walked);
    }

    /// ADR-0012 2026-10-06 item 24 (#392): a full `volume verify` that
    /// passes marks every completed write on the volume `write_verified`
    /// ("this write was fully read back"); a quick verify, which reads File
    /// 0, the front index and the seal only, does not.
    #[test]
    fn a_passing_full_verify_marks_the_volumes_writes_verified_and_a_quick_one_does_not() {
        use crate::tape::fake::FakeTape;

        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-WV", "wv-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-WV'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mem = mem_store_v2_tape("VR-WV", &good, &good);
        let verified = || -> Vec<bool> {
            conn.prepare("SELECT write_verified FROM writes WHERE volume_id = ?1")
                .unwrap()
                .query_map(params![volume_id], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(verified(), vec![false]);
        for (tier, want) in [(Tier::Navigable, false), (Tier::Integrity, true)] {
            let fake = FakeTape::with_files(mem.files.clone(), 4096);
            let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VR-WV",
                volume_id,
                4096,
                tier,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "{tier:?}: {:?}", report.mismatches);
            assert_eq!(verified(), vec![want], "after a passing {tier:?} verify");
        }
    }

    /// No label: the volume File 0 names is verified and the verification is
    /// recorded against IT — and the command costs what the same verify with
    /// the label typed costs, exactly: the same head motions, so File 0 is
    /// read once, not once to find the volume and again to check it.
    #[test]
    fn a_verify_with_no_label_verifies_the_volume_file0_names_at_the_cost_of_one_file0_read() {
        use crate::tape::fake::Op;
        let (conn, volume_id, fake) = loaded_fixture("LV-ONE");
        let mut store = fake_store(&fake);

        let (found, report) = verify_loaded_with_store(
            &conn,
            &mut store,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(
            (found.label.as_str(), found.volume_id),
            ("LV-ONE", volume_id)
        );
        assert_eq!(report.failed, 0, "{:?}", report.mismatches);
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM verification_sessions WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessions, 1, "recorded against the volume File 0 named");
        // ONE contact, however many places might have opened one: the
        // success path of a no-label verify opens exactly the contact a
        // labelled one does, and names the volume File 0 identified
        // (issue #442).
        let contacts = contact_rows(&conn);
        assert_eq!(
            contacts,
            vec![(
                "volume verify".to_string(),
                Some(volume_id),
                Some("ok".to_string()),
                None
            )]
        );

        // The labelled verify of the same tape, for comparison.
        let (conn2, volume_id2, fake2) = loaded_fixture("LV-ONE");
        let mut store2 = fake_store(&fake2);
        volume_verify_with_store(
            &conn2,
            &mut store2,
            "LV-ONE",
            volume_id2,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        let file0 = |ops: &[Op]| ops.iter().filter(|o| **o == Op::ReadHead(0)).count();
        assert_eq!(
            file0(&fake2.ops()),
            1,
            "positive control: a verify reads File 0 once"
        );
        assert_eq!(
            fake.ops(),
            fake2.ops(),
            "the loaded verify moves the head exactly as the labelled one does"
        );
        assert_eq!(fake.moving_rewinds(), fake2.moving_rewinds());
    }

    /// The control that gives the test above its teeth: finding the volume
    /// by a read of its own, and then verifying the way a labelled verify
    /// does, reads File 0 twice. That is the cost `Peeked` removes.
    #[test]
    fn finding_the_volume_by_a_separate_read_would_read_file0_twice() {
        use crate::tape::fake::Op;
        let (conn, volume_id, fake) = loaded_fixture("LV-TWO");
        let mut store = fake_store(&fake);
        let file0 = binding::read_file0_facts(&mut store);
        assert_eq!(file0.uuid.as_deref(), Some(MEM_TAPE_UUID));
        volume_verify_with_store(
            &conn,
            &mut store,
            "LV-TWO",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        let reads = fake.ops().iter().filter(|o| **o == Op::ReadHead(0)).count();
        assert_eq!(reads, 2, "{:?}", fake.ops());
    }

    /// A tape the catalog does not know is refused, naming what File 0
    /// says: no session, and ONE contact, recorded `failed` with the reason
    /// (issue #442) — the drive was opened and File 0 read, which is what a
    /// contact is, exactly as when a label was typed and the tape was wrong.
    /// The contact names no volume: the catalog has none for this tape.
    #[test]
    fn a_verify_with_no_label_refuses_a_tape_the_catalog_does_not_know() {
        let (conn, _, fake) = loaded_fixture("LV-KNOWN");
        conn.execute("UPDATE volumes SET uuid = 'some-other-uuid'", [])
            .unwrap();
        let mut store = fake_store(&fake);

        let err = verify_loaded_with_store(
            &conn,
            &mut store,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains(MEM_TAPE_UUID),
            "names the uuid File 0 carries: {err}"
        );
        assert!(err.contains("no volume with that uuid"), "{err}");
        let rows = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(rows("verification_sessions"), 0);
        let contacts = contact_rows(&conn);
        assert_eq!(contacts.len(), 1, "one contact: {contacts:?}");
        let (operation, volume_id, outcome, detail) = &contacts[0];
        assert_eq!(operation, "volume verify");
        assert_eq!(*volume_id, None, "the catalog has no volume for this tape");
        assert_eq!(outcome.as_deref(), Some("failed"));
        assert!(
            detail
                .as_deref()
                .is_some_and(|d| d.contains("no volume with that uuid")),
            "the reason is recorded: {detail:?}"
        );
        let closed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cartridge_contacts WHERE closed_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(closed, 1, "closed, not left to read as a crash");
        // Verify's contract maps every error to "inconclusive".
        assert_eq!(
            crate::error::ErrorContract::Verify.exit_code(&anyhow::Error::msg(err)),
            crate::error::EXIT_VERIFY_INCONCLUSIVE
        );
    }

    /// A blank or foreign File 0 identifies nothing: refused, not guessed.
    #[test]
    fn a_verify_with_no_label_refuses_a_file0_that_identifies_no_volume() {
        let conn = crate::db::open_memory().unwrap();
        let mut store = MemStore::new(4096);
        let junk = b"not a tapectl tape\n".to_vec();
        store
            .execute(&mut Cursor::new(junk.clone()), junk.len() as u64, false)
            .unwrap();

        let err = verify_loaded_with_store(
            &conn,
            &mut store,
            4096,
            Tier::Navigable,
            site(Operation::VolumeVerify),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("does not identify a volume"), "{err}");
        // The drive was opened and File 0 read: a contact, `failed`, with
        // the reason (issue #442).
        let contacts = contact_rows(&conn);
        assert_eq!(contacts.len(), 1, "{contacts:?}");
        assert_eq!(contacts[0].2.as_deref(), Some("failed"));
        assert!(
            contacts[0]
                .3
                .as_deref()
                .is_some_and(|d| d.contains("does not identify a volume")),
            "{:?}",
            contacts[0]
        );
    }

    /// A label that IS given is checked against File 0 exactly as before:
    /// the loaded tape is another volume's, and the verify is refused,
    /// naming both.
    #[test]
    fn a_label_that_disagrees_with_file0_is_still_refused() {
        let (conn, _, fake) = loaded_fixture("LV-ON-TAPE");
        // Another volume of the catalog, with a uuid of its own.
        conn.execute(
            "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes, status)
             VALUES ('LV-TYPED', 'a-different-uuid', 'lto', 'p', 10485760, 'sealed')",
            [],
        )
        .unwrap();
        let typed_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'LV-TYPED'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut store = fake_store(&fake);

        let err = volume_verify_with_store(
            &conn,
            &mut store,
            "LV-TYPED",
            typed_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("wrong tape"), "{err}");
        assert!(
            err.contains("LV-TYPED") && err.contains("LV-ON-TAPE"),
            "{err}"
        );
    }

    /// Issue #407: `volume verify` opens the drive READ-ONLY, so a sealed
    /// tape shelved with its write-protect tab set — the right way to shelve
    /// one — verifies without sliding the tab. It used to open read-write,
    /// which the st driver refuses on a protected cartridge (EROFS).
    ///
    /// Driven through the real `volume_verify` — its MAM reads, its store
    /// open, the contact and the chain walk — over a write-protected
    /// in-memory tape that refuses a read-write open as st does.
    #[test]
    fn volume_verify_opens_the_drive_read_only_so_a_write_protected_tape_verifies() {
        use crate::store::{injected::InjectedDrive, OpenMode};
        use crate::tape::fake::FakeTape;

        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-WP", "wp-unit", 4, &good, "completed", "staged");
        let mem = mem_store_v2_tape("VR-WP", &good, &good);
        let fake = FakeTape::with_files(mem.files.clone(), 4096);
        fake.write_protect();
        let _drive = InjectedDrive::install(&fake);

        let report = volume_verify(
            &conn,
            &Config::default(),
            "VR-WP",
            "/nonexistent/tapectl-verify-write-protected-nst",
            4096,
            Tier::Integrity,
        )
        .expect("a write-protected sealed tape verifies");
        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);
        assert!(report.checked > 0, "positive control: the tape was read");
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly]);
    }

    /// A clean tape writes a passing session and NO result rows — the table
    /// records failures, not a row per file checked.
    #[test]
    fn a_clean_tape_writes_no_verification_result_rows() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "VR-CLEAN",
            "vc-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-CLEAN'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("VR-CLEAN", &good, &good);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-CLEAN",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);
        assert!(verification_result_rows(&conn).is_empty());
        let outcome: String = conn
            .query_row("SELECT outcome FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(outcome, "passed");
    }

    /// `VerifyReport` must carry the `verification_sessions` row OUT of the
    /// function that created it (issue #295).
    ///
    /// Without this field the session id died inside
    /// `volume_verify_with_store`, which is why `health_logs.session_id` —
    /// declared with a foreign key to that table since `001_initial.sql` —
    /// had no writer for the whole life of the project. `volume_verify` is
    /// the only caller that then collects drive health, and it can only pass
    /// what the report hands it.
    ///
    /// Positive control: the id must EQUAL the row the verify wrote, not
    /// merely be `Some`.
    #[test]
    fn a_verify_carries_its_session_id_out_on_the_report() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"bytes whose verify must be joinable to its session. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "VR-SESSION",
            "vs-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'VR-SESSION'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        let mut store = mem_store_v2_tape("VR-SESSION", &good, &good);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-SESSION",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        let session_id: i64 = conn
            .query_row(
                "SELECT id FROM verification_sessions WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(report.session_id, Some(session_id));
    }

    /// `VerifyReport` must carry the `cartridge_contacts` row OUT of the
    /// seam that opened and closed it (issue #296) — `session_id`'s shape,
    /// for the same reason: `volume_verify` collects drive health only after
    /// the guard is gone, and can only name what the report hands it.
    ///
    /// By VALUE, against a second, unrelated contact opened first, so the
    /// assertion cannot pass on "the first/only contact row" by accident.
    #[test]
    fn a_verify_carries_its_contact_id_out_on_the_report() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"bytes whose verify must name the contact it was made in. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "VR-CONTACT",
            "vc-unit",
            4,
            &good,
            "completed",
            "staged",
        );
        let volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'VR-CONTACT'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        // A decoy contact: an earlier, unrelated one.
        let decoy = site(Operation::VolumeIdentify).open(&conn, None);
        let decoy_id = decoy
            .id()
            .expect("positive control: the decoy contact exists");
        decoy.finish(contact::OUTCOME_OK, None);

        let mut store = mem_store_v2_tape("VR-CONTACT", &good, &good);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-CONTACT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        let verify_contact: i64 = conn
            .query_row(
                "SELECT id FROM cartridge_contacts
                  WHERE volume_id = ?1 AND operation = 'volume verify'",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            verify_contact, decoy_id,
            "positive control: two distinct contacts"
        );
        assert_eq!(report.contact_id, Some(verify_contact));
    }

    /// Finding A5 moved verify, the recovery reader and the quarantine
    /// family out of write.rs; their events keep `tapectl::volume::write` as
    /// their log target, the way `tape::contact_runner::sweep`'s did (item
    /// 343). Every tracing macro in the three production halves names it.
    #[test]
    fn the_moved_events_keep_their_write_rs_target() {
        let mut seen = 0;
        for (name, text) in [
            ("verify.rs", include_str!("verify.rs")),
            ("recovery.rs", include_str!("recovery.rs")),
            ("quarantine.rs", include_str!("quarantine.rs")),
        ] {
            let prod = crate::source_walk::production_text(text);
            assert!(
                prod.contains("const LOG_TARGET: &str = \"tapectl::volume::write\";"),
                "{name} keeps write.rs's log target"
            );
            for mac in ["warn!(", "info!(", "error!(", "debug!(", "trace!("] {
                for (at, _) in prod.match_indices(mac) {
                    let after = &prod[at + mac.len()..];
                    assert!(
                        after.trim_start().starts_with("target: LOG_TARGET,"),
                        "{name}: a `{mac}` at byte {at} does not name LOG_TARGET"
                    );
                    seen += 1;
                }
            }
        }
        // Positive control: verify's 5, recovery's 10 and quarantine's 2.
        assert_eq!(seen, 17, "the scan found every moved event");
    }

    /// Every production path that writes a health row must hand it a
    /// contact (issue #296). The recorder is hardware-free and tested by
    /// value above; what no ungated test can drive is the three CALLERS
    /// (`sg_logs` needs a drive), so their wiring is pinned by source scan —
    /// calibrated by a positive control that the scan found each one.
    #[test]
    fn every_health_writer_passes_its_contact() {
        const SRC: &str = include_str!("verify.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: the production half was separated from the tests"
        );
        // ADR-0012 item 343: the health writer moved beside the contact
        // (`tape/contact_runner/sweep.rs`), which has no test module.
        assert_eq!(
            include_str!("../tape/contact_runner/sweep.rs")
                .matches("health::record(")
                .count(),
            1,
            "health::record must have ONE production caller, record_health_and_drive — a \
             second writer is a second place to forget the contact"
        );
        // Issue #342: verify sweeps INSIDE its store seam now, after the
        // guard closes — `volume_verify` itself takes none, or a verify
        // contact would be swept twice. Pinned below the loop.
        let verify_outer = {
            let f = "pub fn volume_verify(";
            let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
            let end = prod[start..].find("\n}\n").unwrap() + start;
            &prod[start..end]
        };
        assert!(
            !verify_outer[..].contains("\npub(crate) fn ")
                && verify_outer.contains("volume_verify_with_store("),
            "body extraction: volume_verify still reaches its seam and nothing else"
        );
        // ADR-0012 item 343: the sweep's own functions are private to the
        // contact runner, so a second sweep here could only be a second
        // runner contact — its open, its one-contact run or its end. The
        // spellings are live: the seam opens its contact with the first and
        // `close_verify_contact` ends it with `.end(`.
        let body_of = |f: &str| {
            let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
            let end = prod[start..].find("\n}\n").unwrap() + start;
            &prod[start..end]
        };
        assert!(
            body_of("pub fn volume_verify_with_store(").contains("open_contact(")
                && body_of("fn close_verify_contact(").contains(".end("),
            "positive control: verify's one contact is opened in its seam and ended in \
             close_verify_contact"
        );
        for needle in [
            "open_contact(",
            ".run(",
            ".end(",
            "end_with_log_source(",
            "end_with_the_sweep_as_work(",
        ] {
            assert!(
                !verify_outer.contains(needle),
                "volume_verify must take no contact or sweep of its own ({needle}): the seam \
                 takes the one (issue #342)"
            );
        }
        // ADR-0012 item 343: every contact's sweep goes through the contact
        // runner, which passes the id of the guard it holds — the write
        // paths, init and erase through `ContactSlot::run`, verify (whose
        // `close_verify_contact` both seams and their refusals end in, issue
        // #442) through `OpenContact::end`, which consumes the contact. A
        // sweep naming another contact can no longer be spelled at a site,
        // so the per-function scan of the calls' arguments is gone; the
        // runner's tests hold it by value.
    }

    /// A mismatch at a METADATA position is counted by the session and has
    /// no `verification_results` row to occupy: `write_positions.
    /// stage_slice_id` is `NOT NULL`, so only slices have a cursor row to
    /// reference. Asserted, rather than left to be discovered, because the
    /// alternative — relaxing the FK or inventing a cursor row — is the
    /// wrong fix and someone will propose it.
    #[test]
    fn a_metadata_position_mismatch_is_counted_but_not_recordable() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"slice bytes that stay intact throughout. ".repeat(4);
        seed_one_slice_fixture(&conn, "VR-META", "vm-unit", 4, &good, "completed", "staged");
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'VR-META'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Corrupt File 1 (the system guide) instead of the slice.
        let mut store = mem_store_v2_tape("VR-META", &good, &good);
        store.files[1] = b"TAMPERED GUIDE".to_vec();

        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "VR-META",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.mismatches[0].position, 1);
        assert!(
            verification_result_rows(&conn).is_empty(),
            "a metadata position has no write_positions row to reference"
        );
        // The session still counts it, so nothing is silently dropped.
        let failed: i64 = conn
            .query_row("SELECT slices_failed FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(failed, 1);
    }

    /// ADR-0012's 2026-09-17 amendment: a checksum mismatch PROVES the medium
    /// is bad, so the verify that found it must leave the volume
    /// `quarantined` — and the catalog must carry the fact that an operator
    /// tried to read this tape and it failed.
    ///
    /// Before issue #234 `volume_verify` recorded a `verification_sessions`
    /// row and left `volumes.status` alone, so the escape hatch ADR-0012
    /// names twice from its own Tier-3 refusal did not exist.
    #[test]
    fn a_content_hash_mismatch_quarantines_the_volume() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        let rotted = b"the bytes the tape actually holds!! ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-ROT",
            "q-rot-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-ROT'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-ROT'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("Q-ROT", &good, &rotted);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-ROT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();
        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);

        // ADR-0012's 2026-09-17 amendment (issue #242): `status` is the
        // operator's and is never moved by a verify; the medium's condition
        // is its own fact.
        assert_eq!(
            volume_status(&conn, "Q-ROT"),
            "sealed",
            "a verify must never move volumes.status (issue #242)"
        );
        assert_eq!(
            volume_condition(&conn, "Q-ROT"),
            "quarantined",
            "a proven-bad medium must leave the volume's condition quarantined"
        );
        let effect = report.quarantine.as_ref().expect("the report must say so");
        assert_eq!(effect.previous_condition, "ok");
        assert!(effect.condition_changed());
        assert_eq!(effect.proof.len(), 1);
        assert_eq!(
            effect.proof[0].kind,
            crate::store::MismatchKind::ContentHashMismatch
        );
        let events = volume_events(&conn, "Q-ROT");
        assert!(
            events
                .iter()
                .any(|(action, old, new)| action.contains("quarantined")
                    && old == "ok"
                    && new == "quarantined"),
            "the catalog must record the condition transition: {events:?}"
        );
    }

    /// A clean verify changes nothing. The status assertion is the point:
    /// the quarantine is reached from inside the verify transaction, so a
    /// passing tape must come out the other side untouched.
    #[test]
    fn a_clean_verify_leaves_the_volume_status_alone() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"intact slice bytes, repeated a few times. ".repeat(4);
        seed_one_slice_fixture(&conn, "Q-OK", "q-ok-unit", 4, &good, "completed", "current");
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-OK'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-OK'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("Q-OK", &good, &good);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-OK",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 0, "mismatches: {:?}", report.mismatches);
        assert!(report.quarantine.is_none());
        assert_eq!(volume_status(&conn, "Q-OK"), "sealed");
        assert_eq!(volume_condition(&conn, "Q-OK"), "ok");
        assert!(volume_events(&conn, "Q-OK").is_empty());
    }

    /// An unparseable seal marker is `SealUnreadable`, whose own doc has
    /// always said it is the NORMAL signal for an unsealed tape, "never an
    /// error". It must not quarantine — and this goes through the real
    /// `volume_verify_with_store` call site, not the seam, so it proves the
    /// wiring and not just the predicate.
    #[test]
    fn a_seal_unreadable_failure_does_not_quarantine() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"slice bytes that are perfectly fine on tape. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-SEAL",
            "q-seal-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-SEAL'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-SEAL'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("Q-SEAL", &good, &good);
        store.files[5] = b"NOT TOML AT ALL [".to_vec();

        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-SEAL",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);
        assert_eq!(
            report.mismatches[0].kind,
            crate::store::MismatchKind::SealUnreadable
        );
        assert!(
            report.quarantine.is_none(),
            "an unreadable seal is not evidence about the medium"
        );
        assert_eq!(
            volume_status(&conn, "Q-SEAL"),
            "sealed",
            "the volume's status must be exactly what it was"
        );
        assert_eq!(
            volume_condition(&conn, "Q-SEAL"),
            "ok",
            "the volume's condition must be exactly what it was"
        );
        assert!(
            volume_events(&conn, "Q-SEAL").is_empty(),
            "nothing to record: no quarantine happened"
        );
    }

    /// A `MemStore` whose read fails at exactly one position — the issue
    /// #239 drive: it reads File 0, the seal marker and the front index
    /// cleanly, then faults partway through a data slice.
    ///
    /// Deliberately a `Store` wrapper rather than a `MemStore` flag: the
    /// fault has to be seen by the DEFAULT `confirm` (the real `chain_walk`),
    /// which reaches the medium only through `read_file`.
    struct ReadFaultStore {
        inner: MemStore,
        fault_at: u32,
    }

    impl Store for ReadFaultStore {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn std::io::Write) -> Result<u64> {
            if position == self.fault_at {
                // The shape `TapeDevice::read_file_streaming` produces from a
                // kernel read error (`src/tape/ioctl.rs`).
                return Err(TapectlError::TapeIo(
                    "read: Input/output error (os error 5)".to_string(),
                ));
            }
            self.inner.read_file(position, sink)
        }
    }

    /// ISSUE #239. A raw read/transport error at a content position is NOT
    /// evidence about the medium — "we could not read it today" is not "the
    /// bytes are gone" (ADR-0012's 2026-09-17 amendment). A dirty head or a
    /// marginal cable that gets through File 0, the seal and the front index
    /// and then faults on a slice must leave a sound cartridge exactly as it
    /// was, because `quarantined` is what makes a volume stop counting as a
    /// copy.
    ///
    /// Asserted against the `volumes` ROW, not the report: the report is the
    /// thing that would be re-derived, and the row is the fact that silently
    /// takes real coverage to zero.
    #[test]
    fn a_read_error_at_a_content_position_does_not_quarantine() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-DIRTY",
            "q-dirty-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-DIRTY'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-DIRTY'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = ReadFaultStore {
            inner: mem_store_v2_tape("Q-DIRTY", &good, &good),
            fault_at: 4,
        };
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-DIRTY",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.mismatches[0].position, 4);
        assert_eq!(
            volume_status(&conn, "Q-DIRTY"),
            "sealed",
            "a drive fault must leave volumes.status exactly as it was"
        );
        assert_eq!(
            volume_condition(&conn, "Q-DIRTY"),
            "ok",
            "a drive fault must leave volumes.observed_condition exactly as it was"
        );
        assert!(
            !report.mismatches[0].kind.proves_medium_bad(),
            "a read error says nothing about the tape: {:?}",
            report.mismatches[0]
        );
        assert!(
            report.quarantine.is_none(),
            "nothing was quarantined: {:?}",
            report.quarantine
        );
        assert!(
            !volume_events(&conn, "Q-DIRTY")
                .iter()
                .any(|(action, _, _)| action.contains("quarantined")),
            "no quarantine event either: {:?}",
            volume_events(&conn, "Q-DIRTY")
        );

        // Issue #142's columns stop lying as a consequence of the #239
        // split: no hash was compared, so the row is `failed_read` with both
        // sha256 columns NULL — not `failed_checksum` with "read failed: …"
        // sitting in `expected_sha256`, which is what the shared kind
        // produced. Pinned here because it is the same correction on the
        // confirm path, which has no test of its own for this shape.
        let rows = verification_result_rows(&conn);
        assert_eq!(rows.len(), 1, "expected exactly one recorded row: {rows:?}");
        assert_eq!(rows[0].0, "4", "the row must name the failing position");
        assert_eq!(rows[0].1, "failed_read");
        assert!(
            rows[0].2.contains("content_unreadable"),
            "notes must carry the true MismatchKind: {}",
            rows[0].2
        );
        let (expected_sha, actual_sha): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT expected_sha256, actual_sha256 FROM verification_results",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(expected_sha, None, "nothing was hashed, so nothing to say");
        assert_eq!(actual_sha, None, "nothing was hashed, so nothing to say");
    }

    /// ISSUE #239, the short-read half. Fewer bytes came back than the front
    /// index claims. Ambiguous by construction — a truncated write, or a
    /// drive giving up early — and the enum already rules on exactly this
    /// event one position over: `FrontIndexUnreadable`'s arm says "a genuine
    /// I/O or transport error becomes this variant, and so does a short
    /// read; neither distinguishes a bad tape from a dirty drive". Same
    /// event, different position, same epistemics, so the conservative side
    /// applies here too.
    #[test]
    fn a_short_read_at_a_content_position_does_not_quarantine() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-SHORT",
            "q-short-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-SHORT'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-SHORT'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("Q-SHORT", &good, &good);
        // The slice comes back SHORT of the size the front index claims —
        // `chain_walk`'s `want_size > n_read` arm, with the claimed hash
        // left untouched so nothing else can be what failed.
        store.files[4].truncate(good.len() - 1);

        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-SHORT",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        assert_eq!(report.failed, 1, "mismatches: {:?}", report.mismatches);
        assert_eq!(report.mismatches[0].position, 4);
        assert_eq!(
            volume_status(&conn, "Q-SHORT"),
            "sealed",
            "a short read must leave volumes.status exactly as it was"
        );
        assert_eq!(
            volume_condition(&conn, "Q-SHORT"),
            "ok",
            "a short read must leave volumes.observed_condition exactly as it was"
        );
        assert!(
            !report.mismatches[0].kind.proves_medium_bad(),
            "a short read says nothing conclusive about the tape: {:?}",
            report.mismatches[0]
        );
        assert!(
            report.quarantine.is_none(),
            "nothing was quarantined: {:?}",
            report.quarantine
        );
    }

    /// A volume that was ALREADY quarantined reports the fact honestly:
    /// there is fresh evidence, but the condition is not new. A report that
    /// said "QUARANTINED (was ok)" here would be lying.
    #[test]
    fn re_verifying_an_already_quarantined_volume_reports_no_condition_change() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"the bytes the front index promises. ".repeat(4);
        let rotted = b"the bytes the tape actually holds!! ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-AGAIN",
            "q-again-unit",
            4,
            &good,
            "completed",
            "current",
        );
        // Issue #242: an already-quarantined volume stays `sealed` (an
        // operator's status is never overwritten by an observation) with
        // `observed_condition = 'quarantined'` already set.
        conn.execute(
            "UPDATE volumes SET status = 'sealed', observed_condition = 'quarantined' \
             WHERE label = 'Q-AGAIN'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-AGAIN'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let mut store = mem_store_v2_tape("Q-AGAIN", &good, &rotted);
        let report = volume_verify_with_store(
            &conn,
            &mut store,
            "Q-AGAIN",
            volume_id,
            4096,
            Tier::Integrity,
            site(Operation::VolumeVerify),
        )
        .unwrap();

        let effect = report
            .quarantine
            .expect("the evidence is still medium-proving");
        assert_eq!(effect.previous_condition, "quarantined");
        assert!(
            !effect.condition_changed(),
            "the evidence is fresh; the condition is not new"
        );
        assert_eq!(volume_status(&conn, "Q-AGAIN"), "sealed");
        assert_eq!(volume_condition(&conn, "Q-AGAIN"), "quarantined");
    }

    /// A verify's Layout made from front-index TEXT (`fi_trimmed`, its NUL
    /// padding stripped): parsed as the tape map parses it, refused as
    /// verify refuses it, then [`layout_from_entries`] at the text's length.
    fn layout_from_front_index(label: &str, block_size: u64, fi_trimmed: &str) -> Result<Layout> {
        let parsed_fi = format::parse_front_index(fi_trimmed)
            .map_err(|e| front_index_unparseable(label, &e))?;
        layout_from_entries(label, block_size, fi_trimmed.len() as u64, &parsed_fi)
    }

    /// Issue #496: `volume verify`'s progress line showed no total, because
    /// the sum was `None` whenever an entry was unsized, and the Layout a
    /// verify rebuilds from a tape's front index never sizes the seal
    /// (`volume-format-v3.md` §4). From real front-index bytes, the total is
    /// every file the index sizes — File 3 at its own true length — with
    /// the seal left out; and a Layout with nothing sized has none.
    #[test]
    fn a_layout_rebuilt_from_front_index_bytes_has_a_readback_total() {
        let bs = 4096u64;
        let file =
            |position: i32, type_label: &'static str, size: Option<u64>| layout::FrontIndexFile {
                position,
                type_label,
                size_bytes: size,
                sha256_encrypted: size.map(|_| "ab".repeat(32)),
            };
        let files = [
            file(0, "id_thunk", Some(100)),
            file(1, "system_guide", Some(bs + 1)),
            file(2, "restore_sh", Some(200)),
            file(3, "front_index", None),
            file(4, "data_slice", Some(3 * bs)),
            file(5, "seal_marker", None),
        ];
        let text = layout::generate_front_index("RB496", &files);
        let rebuilt = layout_from_front_index("RB496", bs, &text).unwrap();
        assert_eq!(
            rebuilt.entries[5].size_bytes, None,
            "the front index sizes no seal"
        );
        assert_eq!(
            rebuilt.entries[3].size_bytes,
            Some(text.len() as u64),
            "File 3 at its own true length"
        );
        assert!(
            rebuilt.on_tape_bytes().is_err(),
            "positive control: the whole-plan sum is unsized here"
        );
        let file3 = (text.len() as u64).div_ceil(bs) * bs;
        // Files 0..4, block-padded: 1 + 2 + 1 + file 3 + 3 blocks.
        assert_eq!(
            readback_bytes(&rebuilt, None),
            Some(7 * bs + file3),
            "a total, with the unsized seal left out"
        );
        // Sealed short after file 2: files 0 to 2.
        assert_eq!(readback_bytes(&rebuilt, Some(2)), Some(4 * bs));

        let mut unsized_only = rebuilt.clone();
        for e in &mut unsized_only.entries {
            e.size_bytes = None;
        }
        assert_eq!(readback_bytes(&unsized_only, None), None);
    }

    /// `volume identify` names a volume of another layout, as a note
    /// and not a contradiction (it reports, it does not refuse), whether or
    /// not the catalog has ever heard of its uuid.
    #[test]
    fn identify_names_a_tapectl_volume_of_another_layout() {
        use crate::volume::format::foreign_layouts as f;
        for (n, file0) in [
            (2, f::LAYOUT_2_FILE_0.to_string()),
            (4, f::layout_4_file_0()),
        ] {
            let conn = crate::db::open_memory().unwrap();
            let mut store = MemStore::new(FW_BS as usize);
            let mut f0 = file0.into_bytes();
            f0.resize(FW_BS as usize, 0);
            fw_put_file(&mut store, 0, f0);
            let id = identify_contacted(&conn, &mut store, None).expect("identify answers");
            assert!(id.contradiction.is_none(), "{:?}", id.contradiction);
            let note = id.catalog_note.expect("a note names it");
            assert!(
                note.contains(&format!("volume of Layout {n}"))
                    && note.contains("label \"L6-0001\"")
                    && note.contains("the tapectl that wrote it"),
                "{note}"
            );
            // The text itself is still printed as File 0 reads.
            assert!(id.text.contains("TAPECTL ARCHIVAL VOLUME"));
        }
    }

    mod requires_fence {
        use super::super::super::test_support::mem_store_v2_tape_identified;
        use super::super::super::test_support::requires_fence::*;
        use super::*;
        use crate::tape::fake::{FakeTape, Op};
        use crate::volume::format::rewrite_file0;

        // --- ADR-0012 item 344: the reads verify and identify make --------
        //
        // Pinned before verify and identify read File 0, File 3 and the seal
        // through the tape map, and unchanged by it: the tape's motions and
        // the questions asked of the store that move no tape, in order.

        /// DI-5: File 3 reads and does not parse, so the seal is planned from
        /// the contact's one File 0 read (ADR-0012 item 350, Q48: File 0 is not
        /// read again), and the walk reads File 3 and the seal whole.
        #[test]
        fn a_verify_of_a_damaged_file3_reads_file0_once_then_the_seal_is_pinned() {
            use crate::store::journal::{Call, StoreJournal};
            let (conn, volume_id, fake) = fixture("RQ-PIN3", STATED);
            {
                let mut state = fake.state();
                let f3 = &mut state.files[3];
                let at = f3.windows(7).position(|w| w == b"[index]").unwrap();
                f3[at..at + 7].copy_from_slice(b"!!!!!!!");
            }
            let seal = fake.state().files.len() as u32 - 1;
            let mut journal = StoreJournal::new(fake_store(&fake));
            fake.clear_ops();
            let report = volume_verify_with_store(
                &conn,
                &mut journal,
                "RQ-PIN3",
                volume_id,
                4096,
                Tier::Navigable,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert!(report.failed > 0, "{report:?}");
            assert_eq!(
                journal.calls,
                [
                    Call::ReadFileHead(0),
                    Call::ReadFileHead(3),
                    Call::ReadFile(3),
                    Call::ReadFile(seal),
                ]
            );
            assert_eq!(
                fake.ops(),
                [
                    Op::ReadHead(0),
                    Op::Space(2),
                    Op::ReadHead(3),
                    Op::Rewind,
                    Op::Space(3),
                    Op::Read(3),
                    Op::Space(1),
                    Op::Read(5),
                ]
            );
        }

        /// File 0 fails and no chip serial is known: File 3 is read, the seal
        /// alone identifies the tape (`seal_names`), then the walk.
        #[test]
        fn a_verify_identified_by_its_seal_alone_is_pinned() {
            use crate::store::journal::{Call, StoreJournal};
            let (conn, b, fake) = loaded_fixture("L6-PIN");
            fail_file0(&fake, File0Fails::Unreadable);
            let seal = fake.state().files.len() as u32 - 1;
            let mut journal = StoreJournal::new(fake_store(&fake));
            fake.clear_ops();
            let report = volume_verify_with_store(
                &conn,
                &mut journal,
                "L6-PIN",
                b,
                4096,
                Tier::Navigable,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "{:?}", report.mismatches);
            assert_eq!(
                journal.calls,
                [
                    Call::ReadFileHead(0),
                    Call::ReadFileHead(3),
                    Call::ReadFileHead(seal),
                    Call::ReadFile(3),
                    Call::ReadFile(seal),
                ]
            );
            assert_eq!(
                fake.ops(),
                [
                    Op::ReadHead(0),
                    Op::Rewind,
                    Op::Space(3),
                    Op::ReadHead(3),
                    Op::Space(1),
                    Op::ReadHead(5),
                    Op::Rewind,
                    Op::Space(3),
                    Op::Read(3),
                    Op::Space(1),
                    Op::Read(5),
                ]
            );
        }

        /// `volume identify` reads File 0, bounded, and nothing else.
        #[test]
        fn identify_reads_file0_alone_is_pinned() {
            use crate::store::journal::{Call, StoreJournal};
            let (_conn, _id, fake) = fixture("RQ-PINID", STATED);
            let mut journal = StoreJournal::new(fake_store(&fake));
            fake.clear_ops();
            let text = volume_identify(&mut journal).unwrap();
            assert!(text.contains("RQ-PINID"), "{text}");
            assert_eq!(journal.calls, [Call::ReadFileHead(0)]);
            assert_eq!(fake.ops(), [Op::ReadHead(0)]);
        }

        // --- issue #476: a tape's `requires` is checked before its content is read ---

        // ADR-0012 2026-10-06 item 15: every reader refuses a tape needing a
        // feature it does not know. `volume verify`, `volume read-slices` and
        // `volume compact-read` read File 0 at contact for identity only; they
        // now take its claims from the same read (`File0Facts::readable`) and
        // refuse with the text `restore raw-volume` and `catalog rebuild` give,
        // before any content file is read. Each test runs on a `FakeTape`, so
        // "File 0 was the only file the tape was asked for" is read off the
        // recorded head motion.

        fn count(conn: &Connection, table: &str) -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        }

        // ── volume verify ──

        /// THE acceptance test for `volume verify` (#476): the refusal is an
        /// `Err` before the session row exists, so it records no evidence and
        /// quarantines nothing, and `volume verify` exits 3 (inconclusive) —
        /// a tape this tapectl cannot read is not a medium proven bad.
        #[test]
        fn verify_refuses_a_tape_requiring_an_unknown_feature_and_records_no_evidence() {
            for tier in [Tier::Integrity, Tier::Navigable] {
                let (conn, volume_id, fake) = fixture("RQ-V", UNKNOWN);
                let mut store = fake_store(&fake);
                let err = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RQ-V",
                    volume_id,
                    4096,
                    tier,
                    site(Operation::VolumeVerify),
                )
                .unwrap_err();
                let text = err.to_string();
                let code = crate::error::ErrorContract::Verify.exit_code(&anyhow::Error::from(err));
                let err = text;
                assert_refusal(&err, &fake);
                assert_only_file0_was_read(&fake);
                assert_eq!(count(&conn, "verification_sessions"), 0, "{tier:?}");
                assert_eq!(count(&conn, "verification_results"), 0, "{tier:?}");
                let (status, condition): (String, String) = conn
                    .query_row(
                        "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                        params![volume_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(
                    (status.as_str(), condition.as_str()),
                    ("active", "ok"),
                    "{tier:?}: nothing about the volume moved"
                );
                assert_eq!(
                    code,
                    crate::error::EXIT_VERIFY_INCONCLUSIVE,
                    "{tier:?}: inconclusive, not 'the medium is bad'"
                );
                assert_ne!(code, crate::error::EXIT_VERIFY_MEDIUM_BAD);
                let contacts = contact_rows(&conn);
                assert_eq!(contacts.len(), 1, "{contacts:?}");
                assert_eq!(contacts[0].1, Some(volume_id));
                assert_eq!(contacts[0].2.as_deref(), Some("failed"));
                assert!(
                    contacts[0]
                        .3
                        .as_deref()
                        .is_some_and(|d| d.contains("unknown-feature")),
                    "{contacts:?}"
                );
            }
        }

        /// A `requires` that is not a list is refused the same way.
        #[test]
        fn verify_refuses_a_requires_that_is_not_a_list() {
            let (conn, volume_id, fake) = fixture("RQ-VL", "\nrequires = \"parts\"\n");
            let mut store = fake_store(&fake);
            let err = volume_verify_with_store(
                &conn,
                &mut store,
                "RQ-VL",
                volume_id,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("TOML parse failed"), "{err}");
            assert_only_file0_was_read(&fake);
            assert_eq!(count(&conn, "verification_sessions"), 0);
        }

        /// No label: File 0 is read ONCE by `identify` and the contact's own
        /// read is served from those bytes, so the fence adds no read; the
        /// contact names the volume File 0 identified and closes `failed`.
        #[test]
        fn a_verify_with_no_label_refuses_a_tape_requiring_an_unknown_feature() {
            let (conn, volume_id, fake) = fixture("RQ-VLD", UNKNOWN);
            let mut store = fake_store(&fake);
            let err = verify_loaded_with_store(
                &conn,
                &mut store,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap_err()
            .to_string();
            assert_refusal(&err, &fake);
            assert_only_file0_was_read(&fake);
            assert_eq!(count(&conn, "verification_sessions"), 0);
            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "{contacts:?}");
            assert_eq!(contacts[0].1, Some(volume_id), "the volume File 0 named");
            assert_eq!(contacts[0].2.as_deref(), Some("failed"));
        }

        /// The positive control: a File 0 requiring only what this tapectl
        /// knows verifies as before, on the same fixture, and reads more than
        /// File 0.
        #[test]
        fn verify_of_a_tape_requiring_nothing_passes_as_before() {
            let (conn, volume_id, fake) = fixture("RQ-VOK", STATED);
            let mut store = fake_store(&fake);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "RQ-VOK",
                volume_id,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "{:?}", report.mismatches);
            assert!(
                fake.ops().iter().any(|o| matches!(o, Op::Read(_))),
                "the content was read: {:?}",
                fake.ops()
            );
            let outcome: String = conn
                .query_row("SELECT outcome FROM verification_sessions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(outcome, "passed");
        }

        /// DI-2 (#613; `volume-format-v3.md` §1.2 rule 2): a File 0 that
        /// reads but does not parse is a damaged File 0, warned about and not
        /// refused. The verify runs, by the seal, as it does when File 0 does
        /// not read. The quick verify reads no content file and passes; the
        /// full one hashes File 0 against File 3 (§6 step 4) and finds the
        /// damage as the bytes it is, a content hash mismatch at file 0,
        /// which quarantines as any file whose bytes changed on the tape does.
        #[test]
        fn verify_of_a_tape_whose_file0_does_not_parse_is_warned_about_and_runs() {
            for (tier, outcome_wanted, condition_wanted) in [
                (Tier::Navigable, "passed", "ok"),
                (Tier::Integrity, "failed", "quarantined"),
            ] {
                let (conn, volume_id, fake) = fixture(
                    "RQ-VD",
                    "\nrequires = [\"mlkem768x25519\"]\n!! damaged !!\n",
                );
                let mut store = fake_store(&fake);
                let (report, heard) = crate::progress::heard::during(|| {
                    volume_verify_with_store(
                        &conn,
                        &mut store,
                        "RQ-VD",
                        volume_id,
                        4096,
                        tier,
                        site(Operation::VolumeVerify),
                    )
                });
                let report =
                    report.unwrap_or_else(|e| panic!("{tier:?}: a damaged File 0 stopped it: {e}"));
                assert_eq!(
                    heard.count("File 0 does not parse").0,
                    1,
                    "{:?}",
                    heard.stderr
                );
                let (outcome, kinds, condition) = verify_left(&conn, volume_id, &report);
                assert_eq!(outcome, outcome_wanted, "{tier:?}: {:?}", report.mismatches);
                assert_eq!(condition, condition_wanted, "{tier:?}");
                match tier {
                    Tier::Navigable => assert!(kinds.is_empty(), "{kinds:?}"),
                    Tier::Integrity => {
                        assert_eq!(kinds, ["content_hash_mismatch"], "{:?}", report.mismatches);
                        assert_eq!(report.mismatches[0].position, 0);
                    }
                }
            }
        }

        /// DI-2's rule 2, second half: with File 0 damaged, the seal's own
        /// `requires` decides. A seal that states a feature this tapectl does
        /// not know is the chain walk's `SealUnreadable`: the verify runs,
        /// records its session, and quarantines nothing (rule 1: a refusal is
        /// never evidence against the medium).
        #[test]
        fn verify_of_a_damaged_file0_leaves_the_seals_requires_to_decide() {
            let (conn, volume_id, fake) = fixture(
                "RQ-VDS",
                "\nrequires = [\"mlkem768x25519\"]\n!! damaged !!\n",
            );
            let seal_position = fake.state().files.len() - 1;
            let old = fake.state().files[seal_position].clone();
            fake.state().files[seal_position] = rewrite_file0(&old, STATED, UNKNOWN);
            let mut store = fake_store(&fake);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "RQ-VDS",
                volume_id,
                4096,
                Tier::Navigable,
                site(Operation::VolumeVerify),
            )
            .unwrap_or_else(|e| panic!("a damaged File 0 stopped it: {e}"));
            assert_eq!(report.failed, 1, "{:?}", report.mismatches);
            assert_eq!(report.mismatches[0].kind, MismatchKind::SealUnreadable);
            assert!(
                report.mismatches[0].actual.contains("unknown-feature"),
                "{:?}",
                report.mismatches
            );
            assert!(
                report.quarantine.is_none(),
                "never evidence of a bad medium"
            );
            assert_eq!(count(&conn, "verification_sessions"), 1);
        }

        /// What any verify left in the catalog, for every volume: sessions,
        /// result rows, and quarantined volumes.
        fn recorded(conn: &Connection) -> (i64, i64, i64) {
            (
                count(conn, "verification_sessions"),
                count(conn, "verification_results"),
                conn.query_row(
                    "SELECT COUNT(*) FROM volumes WHERE observed_condition = 'quarantined'",
                    [],
                    |r| r.get(0),
                )
                .unwrap(),
            )
        }

        /// #164 with File 0 unable to say which volume this is (#613, after
        /// DI-2): verify `L6-B` with the tape of another volume, `L6-A`, in
        /// the drive, its File 0 damaged or unreadable, and no chip serial.
        /// Nothing on the tape shows it to be `L6-B` (its seal names `L6-A`),
        /// so the verify ends in an `Err` and records NOTHING against either
        /// volume: no session, no result, no quarantine.
        #[test]
        fn a_verify_of_another_volumes_tape_whose_file0_fails_records_nothing() {
            const OTHER_UUID: &str = "99999999-8888-7777-6666-555555555555";
            for how in [File0Fails::Damaged, File0Fails::Unreadable] {
                for tier in [Tier::Integrity, Tier::Navigable] {
                    let (conn, b, _own) = loaded_fixture("L6-B");
                    // The innocent volume whose tape is actually loaded.
                    conn.execute(
                        "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                              capacity_bytes, status)
                         VALUES ('L6-A', ?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
                        params![OTHER_UUID],
                    )
                    .unwrap();
                    let good = b"intact slice bytes, repeated a few times. ".repeat(4);
                    let mem = mem_store_v2_tape_identified("L6-A", OTHER_UUID, None, &good, &good);
                    let fake = FakeTape::with_files(mem.files.clone(), 4096);
                    fail_file0(&fake, how);
                    let mut store = fake_store(&fake);
                    let err = volume_verify_with_store(
                        &conn,
                        &mut store,
                        "L6-B",
                        b,
                        4096,
                        tier,
                        site(Operation::VolumeVerify),
                    )
                    .expect_err("nothing showed the tape to be L6-B")
                    .to_string();
                    assert!(
                        err.contains("nothing on the tape showed it to be volume \"L6-B\""),
                        "{how:?} {tier:?}: {err}"
                    );
                    assert_eq!(recorded(&conn), (0, 0, 0), "{how:?} {tier:?}: recorded");
                }
            }
        }

        /// The seal's half of the rule: on this volume's own tape with File 0
        /// damaged or unreadable and no chip serial, a seal whose `volume`
        /// names ANOTHER label does not identify it, and nothing is recorded.
        /// The positive control: the same tape with the seal naming `L6-B`
        /// is identified by it, and the verify records its session.
        #[test]
        fn a_seal_that_names_another_label_does_not_identify_the_tape() {
            for how in [File0Fails::Damaged, File0Fails::Unreadable] {
                let (conn, b, fake) = loaded_fixture("L6-B");
                fail_file0(&fake, how);
                let seal_position = fake.state().files.len() - 1;
                let old = fake.state().files[seal_position].clone();
                fake.state().files[seal_position] =
                    rewrite_file0(&old, "volume = \"L6-B\"", "volume = \"L6-A\"");
                let mut store = fake_store(&fake);
                let err = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "L6-B",
                    b,
                    4096,
                    Tier::Navigable,
                    site(Operation::VolumeVerify),
                )
                .expect_err("a seal naming L6-A does not identify L6-B")
                .to_string();
                assert!(
                    err.contains("nothing on the tape showed it to be volume \"L6-B\""),
                    "{how:?}: {err}"
                );
                assert_eq!(recorded(&conn), (0, 0, 0), "{how:?}");

                let (conn, b, fake) = loaded_fixture("L6-B");
                fail_file0(&fake, how);
                let mut store = fake_store(&fake);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "L6-B",
                    b,
                    4096,
                    Tier::Navigable,
                    site(Operation::VolumeVerify),
                )
                .unwrap_or_else(|e| panic!("{how:?}: the seal names L6-B: {e}"));
                assert_eq!(report.failed, 0, "{how:?}: {:?}", report.mismatches);
                assert_eq!(count(&conn, "verification_sessions"), 1, "{how:?}");
            }
        }

        /// The state verify left: the session's outcome and the volume's
        /// condition; and the mismatch kinds the report carries (a mismatch
        /// at a metadata position has no `verification_results` row).
        fn verify_left(
            conn: &Connection,
            volume_id: i64,
            report: &VerifyReport,
        ) -> (String, Vec<&'static str>, String) {
            let outcome: String = conn
                .query_row("SELECT outcome FROM verification_sessions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let kinds = report.mismatches.iter().map(|m| m.kind.label()).collect();
            let condition: String = conn
                .query_row(
                    "SELECT observed_condition FROM volumes WHERE id = ?1",
                    params![volume_id],
                    |r| r.get(0),
                )
                .unwrap();
            (outcome, kinds, condition)
        }

        /// DI-5 (#613; `volume-format-v3.md` §6 steps 1 and 2): a File 3 that
        /// reads but is not the one the seal binds (here: altered so it no
        /// longer parses) is the tape's two ends disagreeing. Verify makes its
        /// session, hashes File 3 against the seal BEFORE parsing it, records
        /// a failed verification and quarantines, as the chain walk does for
        /// `front_index_diverges_from_seal` wherever it meets it.
        #[test]
        fn verify_of_a_tape_whose_file3_was_altered_fails_and_quarantines() {
            for tier in [Tier::Integrity, Tier::Navigable] {
                let (conn, volume_id, fake) = fixture("RQ-F3", STATED);
                {
                    // Its `[index]` header damaged in place, same length: File 3
                    // still reads, and no longer parses.
                    let mut state = fake.state();
                    let f3 = &mut state.files[3];
                    let at = f3
                        .windows(7)
                        .position(|w| w == b"[index]")
                        .expect("premise: File 3 has its [index] table");
                    f3[at..at + 7].copy_from_slice(b"!!!!!!!");
                }
                let mut store = fake_store(&fake);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RQ-F3",
                    volume_id,
                    4096,
                    tier,
                    site(Operation::VolumeVerify),
                )
                .unwrap_or_else(|e| panic!("{tier:?}: no verdict was recorded: {e}"));
                assert!(report.failed > 0, "{tier:?}: {report:?}");
                let (outcome, kinds, condition) = verify_left(&conn, volume_id, &report);
                assert_eq!(outcome, "failed", "{tier:?}");
                assert!(
                    kinds.contains(&"front_index_diverges_from_seal"),
                    "{tier:?}: {kinds:?}"
                );
                assert_eq!(condition, "quarantined", "{tier:?}");
            }
        }

        /// Item 347 R3 and item 349 Q33: a File 3 that parses and breaks the
        /// self-consistency rules (an entry gone, a gap in its positions) is
        /// still the Layout this verify walks, as it was before the tape map
        /// judged consistency: the walk records `front_index_inconsistent`,
        /// which proves the medium bad. The map's `Inconsistent` is not
        /// verify's damaged File 3 (`front_index_unreadable`).
        #[test]
        fn verify_of_a_tape_whose_file3_is_inconsistent_records_it_and_quarantines() {
            for tier in [Tier::Integrity, Tier::Navigable] {
                let (conn, volume_id, fake) = fixture("RQ-F3I", STATED);
                {
                    let mut state = fake.state();
                    state.files[3] = tape_map::tests::without_entry(&state.files[3], 4);
                }
                let mut store = fake_store(&fake);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RQ-F3I",
                    volume_id,
                    4096,
                    tier,
                    site(Operation::VolumeVerify),
                )
                .unwrap_or_else(|e| panic!("{tier:?}: no verdict was recorded: {e}"));
                let (outcome, kinds, condition) = verify_left(&conn, volume_id, &report);
                assert_eq!(outcome, "failed", "{tier:?}");
                assert!(
                    kinds.contains(&"front_index_inconsistent"),
                    "{tier:?}: {kinds:?}"
                );
                assert!(
                    !kinds.contains(&"front_index_unreadable"),
                    "{tier:?}: not a damaged File 3: {kinds:?}"
                );
                assert_eq!(condition, "quarantined", "{tier:?}");
            }
        }

        /// DI-5: a File 3 that does not read at all is a failed verification
        /// recorded with `front_index_unreadable`, which (like every read that
        /// never delivered the bytes, issue #239) says nothing about what the
        /// bytes are: the session fails and the volume is NOT quarantined, as
        /// the chain walk already judges this kind (`proves_medium_bad`).
        #[test]
        fn verify_of_a_tape_whose_file3_does_not_read_records_a_failed_session() {
            for tier in [Tier::Integrity, Tier::Navigable] {
                let (conn, volume_id, fake) = fixture("RQ-F3U", STATED);
                fake.state().unreadable.push(3);
                let mut store = fake_store(&fake);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RQ-F3U",
                    volume_id,
                    4096,
                    tier,
                    site(Operation::VolumeVerify),
                )
                .unwrap_or_else(|e| panic!("{tier:?}: no verdict was recorded: {e}"));
                assert!(report.failed > 0, "{tier:?}: {report:?}");
                let (outcome, kinds, condition) = verify_left(&conn, volume_id, &report);
                assert_eq!(outcome, "failed", "{tier:?}");
                assert_eq!(kinds, ["front_index_unreadable"], "{tier:?}");
                assert_eq!(condition, "ok", "{tier:?}: not evidence against the medium");
            }
        }

        /// A seal marker (not File 0) that requires an unknown feature is
        /// the chain walk's finding, as it was: the verify RUNS, records its
        /// session, and reports `SealUnreadable` — inconclusive, never
        /// evidence against the medium (ADR-0012 item 15). The File 0 fence
        /// leaves it alone.
        #[test]
        fn a_seal_only_refusal_is_still_the_chain_walks_finding() {
            let (conn, volume_id, fake) = fixture("RQ-VS", STATED);
            let seal_position = fake.state().files.len() - 1;
            let old = fake.state().files[seal_position].clone();
            // The seal states 2.2.0's `requires = ["mlkem768x25519"]` (item 336).
            let text = String::from_utf8_lossy(&old).to_string();
            let stated = [STATED]
                .into_iter()
                .find(|s| text.contains(s))
                .expect("the seal states requires");
            fake.state().files[seal_position] = rewrite_file0(&old, stated, UNKNOWN);
            let mut store = fake_store(&fake);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "RQ-VS",
                volume_id,
                4096,
                Tier::Navigable,
                site(Operation::VolumeVerify),
            )
            .expect("the verify ran; the seal is a finding, not an error");
            assert_eq!(report.failed, 1, "{:?}", report.mismatches);
            assert_eq!(report.mismatches[0].kind, MismatchKind::SealUnreadable);
            assert!(
                report.mismatches[0].actual.contains("unknown-feature"),
                "{:?}",
                report.mismatches
            );
            assert!(
                report.quarantine.is_none(),
                "never evidence of a bad medium"
            );
            assert_eq!(count(&conn, "verification_sessions"), 1);
        }
    }

    /// Per-call-site contact tests of `volume verify` and `volume identify`
    /// (ADR-0012, issues #193/#164, #320, #421, #443): each contact calls
    /// the corroboration rule, records one contact and takes one sweep.
    /// Moved from `volume::write`'s tests, where they shared its fixtures.
    mod contacts {
        use super::*;
        use crate::volume::test_support::{
            contact_count, identity_with_serial, mam_serial, only_contact, site_observed,
            swept_config, volume_id, wrong_tape,
        };

        /// The rows one verify contact's sweep leaves, asserted by value
        /// (issue #342): every page the fixture's 0x00 lists, once each,
        /// against contact `cid` under the command `volume verify`; and
        /// exactly ONE `health_logs` row, of kind `verify`, naming that
        /// contact, `volume_id` and `session_id` (the `verification_sessions`
        /// row, ADR-0013 §3 — `None` when the verify never made one). Shared
        /// by the completed and the failed case so both assert the SAME
        /// shape.
        fn assert_one_verify_sweep(
            conn: &Connection,
            cid: i64,
            volume_id: i64,
            session_id: Option<i64>,
        ) {
            use crate::tape::log_pages::tests::LISTED;
            let journal: Vec<(u8, Option<i64>, String, i64)> = conn
                .prepare(
                    "SELECT page_code, contact_id, trigger, ok FROM log_page_journal ORDER BY id",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                journal,
                LISTED
                    .iter()
                    .map(|p| (*p, Some(cid), "volume verify".to_string(), 1))
                    .collect::<Vec<_>>(),
                "one sweep: page 0x00 then every listed page, once, against THIS contact, \
                 trigger = the command verbatim"
            );
            /// `(contact_id, operation, volume_id, session_id)`.
            type HealthRow = (Option<i64>, String, Option<i64>, Option<i64>);
            let health: Vec<HealthRow> = conn
                .prepare(
                    "SELECT contact_id, operation, volume_id, session_id FROM health_logs \
                     ORDER BY id",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                health,
                vec![(Some(cid), "verify".to_string(), Some(volume_id), session_id)],
                "exactly one health_logs row, of kind 'verify', naming contact {cid}"
            );
        }

        /// A page 0x03 decode in sg_logs's shape; `data_sets` is the line
        /// sg_logs calls "Total bytes processed" (HP-V3 p64: data sets).
        fn page_0x03(corrected: i64, rereads: i64, data_sets: i64) -> String {
            format!(
                "Read error counter page  [0x3]\n  Errors corrected without substantial \
                 delay = {corrected}\n  Errors corrected with possible delays = 0\n  Total \
                 rewrites or rereads = {rereads}\n  Total errors corrected = 0\n  Total times \
                 correction algorithm processed = 0\n  Total bytes processed = {data_sets}\n  \
                 Total uncorrected errors = 0\n"
            )
        }

        /// A cartridge `RE-CHIP` registered by its chip serial, and the MAM
        /// reading a drive gives with it loaded at load count 7: the contact
        /// names the cartridge and the load, so the read-error figures have
        /// a same-load baseline (issue #495).
        fn re_chip(conn: &Connection) -> crate::tape::mam::MamInfo {
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number)
                 VALUES ('RE-CART', 'LTO-6', 2500000000000, 'RE-CHIP')",
                [],
            )
            .unwrap();
            crate::tape::mam::MamInfo {
                serial: Some("RE-CHIP".to_string()),
                load_count: Some(7),
                ..Default::default()
            }
        }

        fn verification_sessions(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM verification_sessions", [], |r| {
                r.get(0)
            })
            .unwrap()
        }

        // ── issue #164: `volume verify` ──

        /// THE #164 test: verify `L6-B` with `L6-A` in the drive refuses,
        /// errors (a non-zero exit — `cli::volume` propagates this `Err`
        /// rather than reaching `verify_exit_code` at all), and leaves
        /// `verification_sessions` EMPTY FOR BOTH volumes.
        ///
        /// Evidence recorded against the wrong volume is worse than no
        /// evidence, because it refreshes a staleness clock that gates
        /// nothing else; and quarantine is for the volume whose claims were
        /// contradicted, never the innocent one whose label was typed. So
        /// neither row may exist.
        #[test]
        fn verify_refuses_when_file0_names_another_volume_and_records_nothing() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "L6-B", "L6-A", "cb-unit");
            // The innocent volume whose tape is actually loaded.
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('L6-A', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
                [],
            )
            .unwrap();

            let b = volume_id(&conn, "L6-B");
            let err = volume_verify_with_store(
                &conn,
                &mut store,
                "L6-B",
                b,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong tape"), "{err}");
            assert!(err.contains("L6-B"), "must name what was asked for: {err}");
            assert!(err.contains("L6-A"), "must name what was found: {err}");

            assert_eq!(
                verification_sessions(&conn),
                0,
                "no verification_sessions row may exist for EITHER volume"
            );
            let results: i64 = conn
                .query_row("SELECT COUNT(*) FROM verification_results", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(results, 0);
        }

        /// The other half of #164: the CORRECT tape still records the
        /// session exactly as before.
        #[test]
        fn verify_with_the_correct_tape_records_the_session_as_before() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "L6-RIGHT", "L6-RIGHT", "cb-unit");
            let v = volume_id(&conn, "L6-RIGHT");
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "L6-RIGHT",
                v,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "{:?}", report.mismatches);
            let (vol, outcome): (i64, String) = conn
                .query_row(
                    "SELECT volume_id, outcome FROM verification_sessions",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(vol, v);
            assert_eq!(outcome, "passed");
        }

        /// A wrong CARTRIDGE, rather than a wrong volume label: File 0 agrees
        /// with the catalog about which volume this is, but the bound row's
        /// serial and the drive's disagree. Same refusal, same empty table.
        #[test]
        fn verify_refuses_a_wrong_cartridge_and_records_nothing() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "L6-C", "L6-C", "cb-unit");
            let v = volume_id(&conn, "L6-C");
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
                 VALUES ('BC-BOUND', 'LTO-6', 2500000000000, 'SER-BOUND', 'in_use')",
                [],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, 'mam')",
                params![cart, v],
            )
            .unwrap();

            let err = volume_verify_with_store(
                &conn,
                &mut store,
                "L6-C",
                v,
                4096,
                Tier::Integrity,
                site_observed(Operation::VolumeVerify, &mam_serial("SER-LOADED")),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong cartridge"), "{err}");
            assert_eq!(verification_sessions(&conn), 0);
        }

        // ── `volume identify` ──

        /// `identify` REPORTS a contradiction rather than withholding the
        /// answer. Every other contact refuses because it is about to act on
        /// the tape; this one exists to say what is loaded, and it is run
        /// precisely when the catalog and the shelf have stopped agreeing.
        #[test]
        fn identify_reports_the_contradiction_but_still_prints_the_tape() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "ID-VOL", "ID-VOL", "id-unit");
            let v = volume_id(&conn, "ID-VOL");
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
                 VALUES ('BC-ID', 'LTO-6', 2500000000000, 'SER-SHELF', 'in_use')",
                [],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, 'mam')",
                params![cart, v],
            )
            .unwrap();

            let id = volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-DRIVE")),
            )
            .unwrap();
            // The answer is printed, not withheld: the tape's own File 0 comes
            // back intact, and the disagreement rides alongside it.
            assert!(id.text.contains("ID-VOL"), "{}", id.text);
            let why = id
                .contradiction
                .expect("the contradiction must be reported");
            assert!(why.contains("wrong cartridge"), "{why}");
        }

        /// `identify` is what an operator runs when they do NOT know what is
        /// loaded, so a tape this catalog has never heard of is the ANSWER,
        /// not a contradiction: it prints and returns Ok.
        #[test]
        fn identify_prints_a_tape_the_catalog_has_never_heard_of() {
            let conn = crate::db::open_memory().unwrap();
            let data = b"x".repeat(16);
            let mut store = mem_store_v2_tape("NEVER-SEEN", &data, &data);
            let id = volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-ANY")),
            )
            .unwrap();
            assert!(id.text.contains("NEVER-SEEN"), "{}", id.text);
            assert!(
                id.contradiction.is_none(),
                "an absence is not a contradiction"
            );
        }

        // ── issue #443: `identify`'s note and its exit status are ONE lookup ──

        /// `identify` against a catalog holding `rows` (label, uuid, status)
        /// with a tape whose File 0 is `tape_label` / [`MEM_TAPE_UUID`].
        fn identify_with(rows: &[(&str, &str, &str)], tape_label: &str) -> Identified {
            let conn = crate::db::open_memory().unwrap();
            for (label, uuid, status) in rows {
                conn.execute(
                    "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes, status)
                     VALUES (?1, ?2, 'lto', 'p', 10485760, ?3)",
                    params![label, uuid, status],
                )
                .unwrap();
            }
            let data = b"x".repeat(16);
            let mut store = mem_store_v2_tape(tape_label, &data, &data);
            volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-ANY")),
            )
            .unwrap()
        }

        /// A uuid the catalog knows under ANOTHER label is a contradiction —
        /// the same verdict `volume verify` and `restore` refuse it with
        /// ("wrong tape") — so `identify` reports it through its exit status
        /// and says so once, as the contradiction, never as a note beside an
        /// exit 0 (issue #443).
        #[test]
        fn identify_reports_a_uuid_known_under_another_label_as_a_contradiction() {
            let id = identify_with(&[("IN-CATALOG", MEM_TAPE_UUID, "sealed")], "ON-TAPE");

            let why = id
                .contradiction
                .as_deref()
                .expect("the exit status must report it");
            assert!(why.contains("wrong tape"), "{why}");
            assert!(
                why.contains("\"ON-TAPE\"") && why.contains("\"IN-CATALOG\""),
                "{why}"
            );
            assert_eq!(
                id.catalog_note, None,
                "the contradiction is the account; no second, disagreeing line"
            );
            // The tape is still printed.
            assert!(id.text.contains("ON-TAPE"), "{}", id.text);

            // The verdict is the resolver's: the same lookup refuses the same
            // tape for verify and restore, in the same words.
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('IN-CATALOG', ?1, 'lto', 'p', 10485760, 'sealed')",
                params![MEM_TAPE_UUID],
            )
            .unwrap();
            let file0 = binding::file0_facts_from_text(&id.text);
            let refused = loaded::resolve(&conn, &file0).unwrap_err().to_string();
            assert_eq!(refused, why, "one derivation, one wording");
        }

        /// The positive controls: a tape the catalog knows under its own
        /// label is a note with no contradiction, and a tape it has never
        /// heard of is a note with no contradiction too (the answer, not a
        /// contradiction — ADR-0012). The wrong-label test above passes only
        /// if `identify` can tell these three apart.
        #[test]
        fn identify_notes_a_known_tape_and_an_unknown_one_without_contradicting() {
            let known = identify_with(&[("L6-0002", MEM_TAPE_UUID, "sealed")], "L6-0002");
            assert_eq!(known.contradiction, None);
            assert_eq!(
                known.catalog_note.as_deref(),
                Some("catalog: this tape is volume \"L6-0002\" (status sealed)")
            );

            let unknown = identify_with(&[("L6-0002", "some-other-uuid", "sealed")], "L6-0009");
            assert_eq!(unknown.contradiction, None);
            let note = unknown.catalog_note.expect("the catalog does not have it");
            assert!(note.starts_with("catalog: "), "{note}");
            assert!(
                note.contains(&format!("\"L6-0009\" (uuid {MEM_TAPE_UUID})"))
                    && note.contains("no volume with that uuid"),
                "{note}"
            );
        }

        /// A File 0 with no uuid has nothing to look up: no note, no
        /// contradiction.
        #[test]
        fn identify_has_no_note_for_a_file0_that_names_no_uuid() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = MemStore::new(4096);
            let junk = b"not a tapectl tape\n".to_vec();
            store
                .execute(&mut Cursor::new(junk.clone()), junk.len() as u64, false)
                .unwrap();
            let id = volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-ANY")),
            )
            .unwrap();
            assert_eq!(id.catalog_note, None);
            assert_eq!(id.contradiction, None);
        }

        /// A tape that contradicts the catalog TWICE says both: the uuid is
        /// the catalog's under another label, and the label it names is the
        /// catalog's under another uuid.
        #[test]
        fn identify_reports_every_contradiction_it_finds() {
            let id = identify_with(
                &[
                    ("IN-CATALOG", MEM_TAPE_UUID, "sealed"),
                    ("ON-TAPE", "a-different-uuid", "sealed"),
                ],
                "ON-TAPE",
            );
            let why = id.contradiction.expect("contradicted");
            assert!(
                why.contains("wrong tape"),
                "the uuid under another label: {why}"
            );
            assert!(
                why.contains("a-different-uuid"),
                "the label under another uuid: {why}"
            );
            assert_eq!(id.catalog_note, None);
        }

        // ── issue #296: the contact ROW each of these writes ──
        //
        // `operation` and `outcome` are asserted BY VALUE, never by
        // `is_some()`: a row exists either way, and "which command, ending
        // how" is the entire question `cartridge_contacts` was added to
        // answer. Every refusal below records its contact too — the contact
        // happened; the command refusing is what `outcome` is for.

        /// The happy path. One row, `volume verify`, `ok`.
        #[test]
        fn verify_records_one_contact_naming_the_command_and_a_clean_outcome() {
            let conn = crate::db::open_memory().unwrap();
            let good = b"intact slice bytes for the contact row test. ".repeat(4);
            seed_one_slice_fixture(
                &conn,
                "VC-OK",
                "vc-ok-unit",
                4,
                &good,
                "completed",
                "current",
            );
            let v = volume_id(&conn, "VC-OK");
            let mut store = mem_store_v2_tape("VC-OK", &good, &good);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VC-OK",
                v,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "{:?}", report.mismatches);

            assert_eq!(contact_count(&conn), 1);
            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume verify");
            assert_eq!(outcome.as_deref(), Some("ok"));
            assert_eq!(detail, None);
            let vol: Option<i64> = conn
                .query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(vol, Some(v), "the contact names the volume it verified");
        }

        /// A verify that FOUND mismatches returns `Ok` — the non-zero exit is
        /// `verify_exit_code`'s job one layer up — so `finish_result` would
        /// have recorded `ok`. Migration 020 says this table exists for "the
        /// 2031 operator holding a tape with two uncorrected read errors";
        /// that operator must be able to find this contact by its outcome.
        #[test]
        fn a_verify_that_found_mismatches_records_a_failed_contact_not_an_ok_one() {
            let conn = crate::db::open_memory().unwrap();
            let good = b"the only copy of this version, on one tape. ".repeat(4);
            let rotted = b"what the drive actually read back today!!!! ".repeat(4);
            assert_eq!(good.len(), rotted.len());
            seed_one_slice_fixture(
                &conn,
                "VC-ROT",
                "vc-rot-unit",
                4,
                &good,
                "completed",
                "current",
            );
            let v = volume_id(&conn, "VC-ROT");
            let mut store = mem_store_v2_tape("VC-ROT", &good, &rotted);
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VC-ROT",
                v,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap();
            assert_eq!(report.failed, 1, "fixture must actually mismatch");

            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume verify");
            assert_eq!(
                outcome.as_deref(),
                Some("failed"),
                "an Ok(report) with mismatches is not an `ok` contact"
            );
            assert!(
                detail.as_deref().unwrap_or("").contains("mismatched"),
                "the count belongs in detail: {detail:?}"
            );
        }

        /// The refusal shape, for the read seams: a wrong tape records the
        /// contact with a non-OK outcome. The contact happened — a cartridge
        /// was in a drive and File 0 was read off it — even though the
        /// command then refused.
        #[test]
        fn a_verify_refused_for_the_wrong_tape_still_records_its_contact() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "VC-WANT", "VC-LOADED", "vc-w-unit");
            let v = volume_id(&conn, "VC-WANT");
            let err = volume_verify_with_store(
                &conn,
                &mut store,
                "VC-WANT",
                v,
                4096,
                Tier::Integrity,
                site(Operation::VolumeVerify),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong tape"), "{err}");

            assert_eq!(
                verification_sessions(&conn),
                0,
                "issue #164 still holds: no evidence row for either volume"
            );
            assert_eq!(
                contact_count(&conn),
                1,
                "but the CONTACT is recorded — it physically happened"
            );
            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume verify");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail.as_deref().unwrap_or("").contains("wrong tape"),
                "the refusal is the detail: {detail:?}"
            );
        }

        /// Issue #421 (ADR-0012 2026-10-06 item 12): a completed verify
        /// records the read errors its drive corrected, per GiB read, from
        /// the page 0x03 its own sweep journalled — one `events` row naming
        /// the verification session and the contact. Issue #495: the counts
        /// are the verify's own and the denominator is its own bytes. Two
        /// verifies of the same volume in one load (one cartridge, one chip
        /// load count) on an HP drive, the page counting 8 corrected errors
        /// by the first sweep and 48 by the second: the first counts from
        /// the load's zero, the second less the first, so 8 then 40 over the
        /// bytes each readback read, and a rise past the default factor.
        /// Positive control for the "a verify that made no session records
        /// nothing" half: a verify whose tape is empty fails before any
        /// session, takes its sweep, and adds no row.
        #[test]
        fn a_verify_records_its_corrected_read_errors_per_gib() {
            use crate::tape::log_pages::tests::FixtureSource;
            use crate::tape::read_errors;
            let conn = crate::db::open_memory().unwrap();
            let data = b"read-error trend fixture bytes, repeated. ".repeat(4);
            seed_one_slice_fixture(&conn, "RE-VOL", "re-unit", 4, &data, "completed", "staged");
            let v = volume_id(&conn, "RE-VOL");
            let tmp = tempfile::TempDir::new().unwrap();
            let config = swept_config(tmp.path());
            let identity = identity_with_serial(Some("XYZZY_A1"));
            let mam = re_chip(&conn);
            let mut verifies = Vec::new();
            for (corrected, rereads, data_sets) in [(8, 1, 10), (48, 1, 20)] {
                let src = std::cell::RefCell::new(FixtureSource::default());
                src.borrow_mut()
                    .text
                    .insert(0x03, page_0x03(corrected, rereads, data_sets));
                let mut store = mem_store_v2_tape("RE-VOL", &data, &data);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RE-VOL",
                    v,
                    4096,
                    Tier::Integrity,
                    ContactSite::new(
                        &config,
                        Operation::VolumeVerify,
                        TEST_DEVICE,
                        Medium::Observed {
                            backend: &config.backends.lto[0],
                            mam: &mam,
                        },
                    )
                    .with_drive_identity(&identity)
                    .with_log_source(&src),
                )
                .unwrap();
                verifies.push((
                    report.session_id.unwrap(),
                    report.contact_id.unwrap(),
                    report
                        .verify_bytes
                        .expect("a full verify reads the whole tape"),
                ));
            }
            let bytes = verifies[0].2;
            assert_eq!(verifies[1].2, bytes, "the same tape, the same readback");
            let gib = bytes as f64 / (1u64 << 30) as f64;

            let rows: Vec<(i64, Option<String>, String)> = conn
                .prepare(
                    "SELECT entity_id, new_value, details FROM events WHERE action = ?1 \
                     ORDER BY id",
                )
                .unwrap()
                .query_map([read_errors::EVENT_ACTION], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(rows.len(), 2, "one row per completed verify: {rows:?}");
            let first_contact = verifies[0].1;
            for (
                ((entity, value, details), (session, contact, _)),
                (corrected, rereads, baseline),
            ) in rows.iter().zip(&verifies).zip([
                (8, 1, serde_json::Value::Null),
                (40, 0, first_contact.into()),
            ]) {
                assert_eq!(*entity, v);
                let rate = corrected as f64 / gib;
                assert_eq!(value.as_deref(), Some(format!("{rate:.6}").as_str()));
                let d: serde_json::Value = serde_json::from_str(details).unwrap();
                assert_eq!(d["session_id"], *session, "{d}");
                assert_eq!(d["contact_id"], *contact, "{d}");
                assert_eq!(d["drive_serial"], "XYZZY_A1", "{d}");
                assert_eq!(d["verify_bytes"], bytes, "{d}");
                assert_eq!(d["scope"], "same_load", "{d}");
                assert_eq!(d["baseline_contact_id"], baseline, "{d}");
                assert_eq!(d["corrected"], corrected, "{d}");
                assert_eq!(d["data_sets"], 10, "{d}");
                assert_eq!(d["rereads_per_gib"], rereads as f64 / gib, "{d}");
            }
            let trends = read_errors::trends(&conn).unwrap();
            assert_eq!(trends.len(), 1, "{trends:?}");
            assert_eq!(trends[0].cartridge, "RE-CART", "the contact names it");
            let rise = trends[0]
                .rising(read_errors::DEFAULT_RISE_FACTOR)
                .expect("8 -> 40 errors over the same bytes is past a 2x factor");
            assert_eq!((rise.previous, rise.newest), (8.0 / gib, 40.0 / gib));

            // A verify that made no session (the volume's tape is empty: the
            // front-index read fails) is swept, and records no figures.
            let src = std::cell::RefCell::new(FixtureSource::default());
            src.borrow_mut().text.insert(0x03, page_0x03(999, 0, 30));
            let mut empty = crate::store::MemStore::new(4096);
            let failed = volume_verify_with_store(
                &conn,
                &mut empty,
                "RE-VOL",
                v,
                4096,
                Tier::Integrity,
                ContactSite::new(
                    &config,
                    Operation::VolumeVerify,
                    TEST_DEVICE,
                    Medium::NoBackend,
                )
                .with_drive_identity(&identity)
                .with_log_source(&src),
            );
            assert!(failed.is_err(), "positive control: this verify fails");
            let after: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE action = ?1",
                    [read_errors::EVENT_ACTION],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(after, 2, "a verify with no session records no figures");
        }

        /// Review of #421: a `--quick` verify reads File 0, the front index
        /// and the seal — a few MB — so its page 0x03 rate is a sample of
        /// nothing, and comparing it with full readbacks flags a healthy
        /// cartridge (0.0 then anything is a rise past any factor). Only a
        /// full verify is recorded. Full, quick, full, in one load: the page
        /// counts 8 corrected, then 8 (the quick read corrected none), then
        /// 17. Two points, 8 and 9 per GiB of the readback (#495: the third
        /// counts from the quick verify's reading, the previous contact in
        /// the load), and no rise. Seen failing before the tier guard: three
        /// rows, and the trend rose from 0.000.
        #[test]
        fn a_quick_verify_records_no_read_error_figures() {
            use crate::tape::log_pages::tests::FixtureSource;
            use crate::tape::read_errors;
            let conn = crate::db::open_memory().unwrap();
            let data = b"read-error tier fixture bytes, repeated. ".repeat(4);
            seed_one_slice_fixture(&conn, "RQ-VOL", "rq-unit", 4, &data, "completed", "staged");
            let v = volume_id(&conn, "RQ-VOL");
            let tmp = tempfile::TempDir::new().unwrap();
            let config = swept_config(tmp.path());
            let identity = identity_with_serial(Some("XYZZY_A1"));
            let mam = re_chip(&conn);
            let mut bytes = Vec::new();
            for (tier, corrected, data_sets) in [
                (Tier::Integrity, 8, 10),
                (Tier::Navigable, 8, 11),
                (Tier::Integrity, 17, 21),
            ] {
                let src = std::cell::RefCell::new(FixtureSource::default());
                src.borrow_mut()
                    .text
                    .insert(0x03, page_0x03(corrected, 0, data_sets));
                let mut store = mem_store_v2_tape("RQ-VOL", &data, &data);
                let report = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "RQ-VOL",
                    v,
                    4096,
                    tier,
                    ContactSite::new(
                        &config,
                        Operation::VolumeVerify,
                        TEST_DEVICE,
                        Medium::Observed {
                            backend: &config.backends.lto[0],
                            mam: &mam,
                        },
                    )
                    .with_drive_identity(&identity)
                    .with_log_source(&src),
                )
                .unwrap();
                assert!(report.session_id.is_some(), "{tier:?} made a session");
                bytes.push(report.verify_bytes);
            }
            assert!(bytes[1].is_none(), "a quick verify has no readback bytes");
            let gib = bytes[0].unwrap() as f64 / (1u64 << 30) as f64;
            let tiers: Vec<String> = conn
                .prepare("SELECT details FROM events WHERE action = ?1 ORDER BY id")
                .unwrap()
                .query_map([read_errors::EVENT_ACTION], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|d| {
                    let d: serde_json::Value = serde_json::from_str(&d.unwrap()).unwrap();
                    d["tier"].as_str().unwrap_or("<none>").to_string()
                })
                .collect();
            assert_eq!(
                tiers,
                ["full", "full"],
                "only the full verifies are recorded"
            );
            let trends = read_errors::trends(&conn).unwrap();
            assert_eq!(trends.len(), 1, "{trends:?}");
            let rates: Vec<_> = trends[0]
                .points
                .iter()
                .map(|p| p.corrected_per_gib)
                .collect();
            assert_eq!(rates, [Some(8.0 / gib), Some(9.0 / gib)]);
            assert_eq!(
                trends[0].rising(read_errors::DEFAULT_RISE_FACTOR),
                None,
                "8 -> 9 is no rise"
            );
        }

        /// Issue #342: `volume verify`'s post-command sweep lives INSIDE its
        /// store seam now, after the guard closes, so the completed verify
        /// on a `MemStore` is swept exactly once — each page read once
        /// (ADR-0013's read-to-clear hazard), the reading naming the contact,
        /// the volume and the `verification_sessions` row the verify made.
        /// The seam is driven with a drive it can sweep (`swept_config`
        /// claims [`TEST_DEVICE`]), the log pages answered by a fixture.
        ///
        /// This inverts the pre-#342 test in this spot, which asserted the
        /// seam took NO reading because `volume_verify` took it outside the
        /// seam after a `?` — the `?` that skipped the sweep on every failed
        /// verify. `volume_verify` now takes none of its own; see
        /// `every_health_writer_passes_its_contact` for the no-double pin.
        ///
        /// Negative control (run by hand, not committed): move the sweep
        /// back out to `volume_verify` and this fails at the journal
        /// assertion with an empty list.
        #[test]
        fn a_completed_verify_on_memstore_is_swept_once_inside_its_seam() {
            use crate::tape::log_pages::tests::{assert_each_page_read_once, FixtureSource};
            let conn = crate::db::open_memory().unwrap();
            let data = b"verify seam health fixture bytes. ".repeat(4);
            seed_one_slice_fixture(
                &conn,
                "VSH-VOL",
                "vsh-unit",
                4,
                &data,
                "completed",
                "staged",
            );
            let v = volume_id(&conn, "VSH-VOL");
            let mut store = mem_store_v2_tape("VSH-VOL", &data, &data);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = swept_config(tmp.path());
            let src = std::cell::RefCell::new(FixtureSource::default());
            let identity = identity_with_serial(Some("XYZZY_A1"));
            let report = volume_verify_with_store(
                &conn,
                &mut store,
                "VSH-VOL",
                v,
                4096,
                Tier::Integrity,
                ContactSite::new(
                    &config,
                    Operation::VolumeVerify,
                    TEST_DEVICE,
                    Medium::NoBackend,
                )
                .with_drive_identity(&identity)
                .with_log_source(&src),
            )
            .unwrap();
            assert_eq!(report.failed, 0, "positive control: a clean verify");
            let cid = report.contact_id.expect("positive control: a contact");
            let session_id = report
                .session_id
                .expect("positive control: a completed verify records its session");
            assert_eq!(only_contact(&conn).1.as_deref(), Some("ok"));
            assert!(
                report.drive_health_note.is_none(),
                "a backend that resolves must not report health as skipped: {:?}",
                report.drive_health_note
            );

            assert_one_verify_sweep(&conn, cid, v, Some(session_id));
            assert_each_page_read_once(&src.borrow().reads);
        }

        /// Review 15 delta w1-tape-2: a backend IS configured for the
        /// device but its `device_sg` fails #329's pairing check (here
        /// empty: not declared and not derivable), so the sweep is not
        /// taken. The report's note names that pairing problem; it never
        /// says no `[[backends.lto]]` entry is configured, which is false.
        /// Positive control: with no backend at all the note says exactly
        /// that.
        #[test]
        fn a_mispaired_backend_s_verify_note_names_the_pairing_problem() {
            let run = |config: &Config| {
                let conn = crate::db::open_memory().unwrap();
                let data = b"verify mispaired note fixture bytes. ".repeat(4);
                seed_one_slice_fixture(
                    &conn,
                    "VMP-VOL",
                    "vmp-unit",
                    4,
                    &data,
                    "completed",
                    "staged",
                );
                let v = volume_id(&conn, "VMP-VOL");
                let mut store = mem_store_v2_tape("VMP-VOL", &data, &data);
                volume_verify_with_store(
                    &conn,
                    &mut store,
                    "VMP-VOL",
                    v,
                    4096,
                    Tier::Integrity,
                    ContactSite::new(
                        config,
                        Operation::VolumeVerify,
                        TEST_DEVICE,
                        Medium::NoBackend,
                    ),
                )
                .unwrap()
                .drive_health_note
                .expect("no sweep was taken, so the report says so")
            };
            let tmp = tempfile::TempDir::new().unwrap();
            let none = run(&Config::default());
            assert!(
                none.contains("no [[backends.lto]] entry configured"),
                "positive control: no backend at all says so: {none}"
            );

            let mut config = swept_config(tmp.path());
            config.backends.lto[0].device_sg = String::new();
            let note = run(&config);
            assert!(
                !note.contains("no [[backends.lto]] entry"),
                "a configured backend is not 'no entry': {note}"
            );
            assert!(
                note.contains("device_sg") && note.contains("\"lto0\""),
                "names the backend's pairing problem: {note}"
            );
            assert!(
                note.contains("The verification above is unaffected."),
                "{note}"
            );
        }

        /// Issue #342, the outcome that took no sweep at all before it: a
        /// verify whose STORE fails — here an empty `MemStore`, so File 0 is
        /// an absence (lenient) and the front-index read at File 3 is the
        /// error — returns `Err` from the seam, closes its contact `failed`,
        /// and is swept exactly as a completed verify is. A read error at
        /// File 3 is precisely the contact whose read-error counters (page
        /// 0x03) the record wants. No `verification_sessions` row exists,
        /// so the reading names no session.
        ///
        /// Before this, `volume_verify` swept after `volume_verify_with_store(..)?`,
        /// so this outcome left zero `log_page_journal` rows and zero
        /// `health_logs` rows.
        ///
        /// Negative control (run by hand, not committed): put the sweep
        /// back behind a `?` — sweep only on `Ok` — and this fails at the
        /// journal assertion with an empty list.
        #[test]
        fn a_verify_that_failed_on_a_store_error_is_swept_once_too() {
            use crate::tape::log_pages::tests::{assert_each_page_read_once, FixtureSource};
            let conn = crate::db::open_memory().unwrap();
            let data = b"verify seam health fixture bytes. ".repeat(4);
            seed_one_slice_fixture(
                &conn,
                "VSE-VOL",
                "vse-unit",
                4,
                &data,
                "completed",
                "staged",
            );
            let v = volume_id(&conn, "VSE-VOL");
            let mut store = MemStore::new(4096);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = swept_config(tmp.path());
            let src = std::cell::RefCell::new(FixtureSource::default());
            let identity = identity_with_serial(Some("XYZZY_A1"));
            let err = volume_verify_with_store(
                &conn,
                &mut store,
                "VSE-VOL",
                v,
                4096,
                Tier::Integrity,
                ContactSite::new(
                    &config,
                    Operation::VolumeVerify,
                    TEST_DEVICE,
                    Medium::NoBackend,
                )
                .with_drive_identity(&identity)
                .with_log_source(&src),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("no file recorded at position 3"),
                "positive control: the store itself failed the verify: {err}"
            );
            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume verify");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail.as_deref().unwrap_or("").contains("position 3"),
                "the contact's detail is the store error: {detail:?}"
            );
            let cid: i64 = conn
                .query_row("SELECT id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            let sessions: i64 = conn
                .query_row("SELECT COUNT(*) FROM verification_sessions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(sessions, 0, "the failed verify recorded no session to name");

            assert_one_verify_sweep(&conn, cid, v, None);
            assert_each_page_read_once(&src.borrow().reads);
        }

        /// Issue #650 D7 (ADR-0012 item 345): verify's sweep takes its
        /// trigger (`log_page_journal.trigger`) and its kind of reading
        /// (`health_logs.operation`) from its site, as every other read
        /// path does, and spells neither itself. It once hard-coded both
        /// ("volume verify", `Reading::Verify`). Every caller passes a
        /// `VolumeVerify` site, so no production path or test could tell
        /// the two apart. This one runs verify's own seam on a site of
        /// another operation as well, which only a sweep that reads its
        /// site gets right.
        #[test]
        fn a_verify_sweeps_under_its_sites_trigger_and_reading() {
            use crate::tape::log_pages::tests::FixtureSource;
            for op in [Operation::VolumeVerify, Operation::RestoreUnit] {
                let conn = crate::db::open_memory().unwrap();
                let data = b"verify seam health fixture bytes. ".repeat(4);
                seed_one_slice_fixture(
                    &conn,
                    "VST-VOL",
                    "vst-unit",
                    4,
                    &data,
                    "completed",
                    "staged",
                );
                let v = volume_id(&conn, "VST-VOL");
                let mut store = MemStore::new(4096);
                let tmp = tempfile::TempDir::new().unwrap();
                let config = swept_config(tmp.path());
                let src = std::cell::RefCell::new(FixtureSource::default());
                let identity = identity_with_serial(Some("XYZZY_A1"));
                let _ = volume_verify_with_store(
                    &conn,
                    &mut store,
                    "VST-VOL",
                    v,
                    4096,
                    Tier::Integrity,
                    ContactSite::new(&config, op, TEST_DEVICE, Medium::NoBackend)
                        .with_drive_identity(&identity)
                        .with_log_source(&src),
                );
                let triggers: Vec<String> = conn
                    .prepare("SELECT DISTINCT trigger FROM log_page_journal")
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                assert_eq!(triggers, [op.as_str()], "{op:?}: the trigger is the site's");
                let reading: String = conn
                    .query_row("SELECT operation FROM health_logs", [], |r| r.get(0))
                    .unwrap_or_else(|e| panic!("{op:?}: one reading: {e}"));
                assert_eq!(
                    reading,
                    op.reading().as_str(),
                    "{op:?}: the reading is the site's"
                );
            }
        }

        /// A verify with no label that is refused after File 0 (a tape the
        /// catalog does not know) closes its contact `failed` AND takes the
        /// contact's one sweep, as a labelled verify that failed does
        /// (issue #442): once, against that contact, naming no volume —
        /// the catalog has none for this tape.
        #[test]
        fn a_no_label_verify_refused_after_file0_is_swept_once_too() {
            use crate::tape::log_pages::tests::{
                assert_each_page_read_once, FixtureSource, LISTED,
            };
            let conn = crate::db::open_memory().unwrap();
            let data = b"no-label refusal sweep fixture bytes. ".repeat(4);
            let mut store = mem_store_v2_tape("NOT-IN-CATALOG", &data, &data);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = swept_config(tmp.path());
            let src = std::cell::RefCell::new(FixtureSource::default());
            let identity = identity_with_serial(Some("XYZZY_A1"));

            let err = verify_loaded_with_store(
                &conn,
                &mut store,
                4096,
                Tier::Integrity,
                ContactSite::new(
                    &config,
                    Operation::VolumeVerify,
                    TEST_DEVICE,
                    Medium::NoBackend,
                )
                .with_drive_identity(&identity)
                .with_log_source(&src),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("no volume with that uuid"), "{err}");

            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume verify");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("no volume with that uuid"),
                "{detail:?}"
            );
            let cid: i64 = conn
                .query_row("SELECT id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_each_page_read_once(&src.borrow().reads);
            let swept_pages: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM log_page_journal WHERE contact_id = ?1",
                    params![cid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                swept_pages as usize,
                LISTED.len(),
                "page 0x00 then every listed page (LISTED opens with 0x00), once, against \
                 THIS contact"
            );
            let health: Vec<(Option<i64>, Option<i64>)> = conn
                .prepare("SELECT contact_id, volume_id FROM health_logs")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(
                health,
                vec![(Some(cid), None)],
                "one health reading, on the contact, naming no volume"
            );
        }

        /// `identify` runs against whatever tape is loaded, so `volume_id` is
        /// NULL by construction — one of the two cases migration 020 names
        /// for that column being nullable. The volume File 0 CLAIMS is a
        /// claim, not the command's subject.
        #[test]
        fn identify_records_a_contact_with_no_volume_and_no_contradiction() {
            let conn = crate::db::open_memory().unwrap();
            let data = b"y".repeat(16);
            let mut store = mem_store_v2_tape("ID-NEVER-SEEN", &data, &data);
            volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-ANY")),
            )
            .unwrap();

            assert_eq!(contact_count(&conn), 1);
            let (operation, outcome, _) = only_contact(&conn);
            assert_eq!(operation, "volume identify");
            assert_eq!(outcome.as_deref(), Some("ok"));
            let vol: Option<i64> = conn
                .query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                vol, None,
                "`identify` takes no label; the tape's own claim is not the catalog's"
            );
        }

        /// `identify` returns `Ok` on a contradiction — the answer is
        /// printed, never withheld — but the CLI turns it into a non-zero
        /// exit, and that is how the contact ENDED.
        #[test]
        fn an_identify_that_contradicts_the_catalog_records_a_failed_contact() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "IDC-VOL", "IDC-VOL", "idc-unit");
            let v = volume_id(&conn, "IDC-VOL");
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number, status)
                 VALUES ('BC-IDC', 'LTO-6', 2500000000000, 'SER-SHELF', 'in_use')",
                [],
            )
            .unwrap();
            let cart = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO cartridge_volumes (cartridge_id, volume_id, identity_source)
                 VALUES (?1, ?2, 'mam')",
                params![cart, v],
            )
            .unwrap();

            let id = volume_identify_corroborated(
                &conn,
                &mut store,
                site_observed(Operation::VolumeIdentify, &mam_serial("SER-DRIVE")),
            )
            .unwrap();
            assert!(id.contradiction.is_some(), "fixture must contradict");

            let (operation, outcome, detail) = only_contact(&conn);
            assert_eq!(operation, "volume identify");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail.as_deref().unwrap_or("").contains("wrong cartridge"),
                "{detail:?}"
            );
        }
    }
}

#[cfg(test)]
mod seal_names_tests {
    //! #644 item 5 (ADR-0012 item 344): verify's contact takes a seal for
    //! one only where rule 6 accepts it (`tape_map::accepts`).
    use super::seal_names;
    use crate::volume::restore::short_tape::{self, LABEL};

    #[test]
    fn a_seal_rule_6_does_not_accept_names_no_volume() {
        // The control: a short tape's short seal, before the plan.
        let mut t = short_tape::short_tape();
        assert!(seal_names(&mut t.store, t.planned_seal, LABEL));
        assert!(!seal_names(&mut t.store, t.planned_seal, "OTHER01"));

        // The seal moved one file on: before the plan, it states file_count
        // = K+2 at position K+2, so it seals no tape ending there.
        let k = t.ended_after;
        let seal = t.store.files[k as usize + 1].clone();
        t.store.files.truncate(k as usize + 1);
        t.store.syncs.truncate(k as usize + 1);
        t.store.files.push(seal);
        t.store.files.insert(4, b"stand-in".to_vec());
        t.store.syncs.push(false);
        t.store.syncs.push(false);
        assert!(k + 2 < t.planned_seal, "the seal stays before the plan");
        assert!(
            !seal_names(&mut t.store, t.planned_seal, LABEL),
            "a seal rule 6 does not accept identified the tape"
        );
    }
}
