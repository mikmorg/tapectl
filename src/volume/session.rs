//! The write session: the §9 typestate machine, exactly
//! (`docs/design/v2-open-questions.md` §9, quoted below; the state
//! table/transition rules it implements live in
//! `docs/design/layout-session.md`). `write.rs` shrinks to CLI orchestration
//! around this (T8); this module owns the state machine itself.
//!
//! ```text
//! Layout::build(conn, cfg, label, batch)  -> BuiltLayout
//!     generators run ONCE; every generated zone materialized to the session
//!     staging dir (frozen bytes, §2.2); envelope permutation applied (§2.1);
//!     front index emitted with all hashes; entry order = format order.
//! BuiltLayout::validate(keys, oracle)     -> ValidatedLayout | Vec<LayoutError>
//!     tri-layer L1: staged slices exist at their recorded size (full hash
//!     only under `--prewrite-hash`, ADR-0012 2026-09-30 later amendment);
//!     size/hash-check frozen zones;
//!     capacity = Σ block-padded + enospc_buffer vs oracle; keys + escrow.
//! ValidatedLayout::plan(conn)             -> PlannedSession
//!     writes rows 'planned' + write_positions 'pending' (slices only — schema).
//! PlannedSession::execute(store)          -> Executing… -> ReadyToSeal
//!     rewind; per entry: SIGINT check (between entries only; mid-file kill =
//!     crash = startup sweep); stream from disk through the write pipeline
//!     (reader thread -> hasher thread -> store.execute(src, len, sync) on
//!     this thread, #390); slice entries update their cursor row
//!     ('written' + sha256_on_volume). Inline-hash mismatch (tri-layer L2,
//!     judged before the file's last block reaches the store) or
//!     ENOSPC  =>  Abort: tape stays UNSEALED, writes 'aborted', staging kept.
//! ReadyToSeal::seal(store)                -> SealedPending
//!     regenerate the seal marker with the real sealed_at; write it (sync mark).
//! SealedPending::confirm(store, tier)     -> SessionEnd
//!     store.confirm (chain walk, §10); verification_sessions row (verify_type =
//!     full|quick); pass => ONE transaction: writes 'completed', snapshots
//!     'current', volumes 'sealed'. Three outcomes, not two, on a mismatch
//!     (ADR-0012's 2026-09-18 amendment, issues #260/#267):
//!     `Evidence::proves_medium_bad` true => volumes.observed_condition
//!     'quarantined' (status untouched, issue #242), writes 'aborted', staging
//!     kept; false => Inconclusive — nothing touched (no seal, no
//!     observed_condition write), writes 'interrupted' so `volume resume` can
//!     re-enter confirm (idempotent).
//! ```
//!
//! Each phase's operations exist only on its type, so an invalid order is
//! unrepresentable: e.g. there is no `BuiltLayout::seal`, no
//! `PlannedSession::confirm` — you can only call the next step for the type
//! you actually hold. In particular, no code path other than
//! [`ReadyToSeal::seal`] can ever produce a `SealMarker` write (sacred
//! invariant 1, `v2-implementation-plan.md`): sealing is unreachable unless
//! `execute` ran every non-seal entry to completion. `SealedPending` now has
//! a SECOND construction site (`InterruptedSession::resume_checking`'s
//! `AlreadySealed` arm, ADR-0012's 2026-09-21 amendment) besides
//! `ReadyToSeal::seal`'s return — this is still safe, because `SealedPending`
//! asserts only "a seal marker exists at the Layout's seal position" and its
//! one operation (`confirm`) only ever *reads* the store; the invariant this
//! module protects is that nothing but `ReadyToSeal::seal` ever *writes* one.
//!
//! `ExecuteOutcome`/`ResumeOutcome` stand in for the flow block's single
//! "SessionEnd" box: Rust has no single type for "one of several typed
//! successor states," so each fan-out point (execute can end Ready,
//! Interrupted, or Aborted; confirm can end Sealed, Inconclusive or
//! Quarantined; resume adds Quarantined and Confirming to execute's three) is
//! its own small enum. The state *names* match `layout-session.md`'s table
//! exactly; only the Rust-level packaging is invented here.
//!
//! Status: all four T6-required behaviors landed test-first (happy path;
//! hash-mismatch clean abort; ENOSPC clean abort; SIGINT interrupt +
//! resume), plus two bonus resume-path tests (restart-from-BOT; the File-0
//! identity check's quarantine branch) — see the module's test section.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::busy::{self, BusyPolicy};
use crate::error::{Result, TapectlError};
use crate::pipeline::{self, BufferPool, Verdict};
use crate::staging;
use crate::store::{
    Checkpoint, Checkpoints, ConfirmPlan, EarlyWarning, Evidence, Protection, ReadOrder,
    SealLocation, SmallRead, Store, Tier,
};
use crate::tape::lbp::LbpReadPolicy;

use super::build::{BuildUnit, BuiltLayout};
use super::format;
use super::layout;
use super::layout_model::{
    ContentSource, KeyAvailability, Layout, LayoutEntry, LayoutError, SliceCheck, ZoneKind,
};
use super::tape_map;

// ── the ending (#420, 1.6.0) ──

/// How a write session's tape ends (`volume-format-v3.md` §5, §5.2 W4;
/// `layout-session.md` "The short ending"). Decided once: by `run_entries`
/// after the entry in which the drive's early warning came, by a resume from
/// the recorded warning or the seal it found, and never changed after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// The full seal at the planned position M, `ended_after = M-1`: no
    /// early warning, or one in the last data slice (W4).
    Full,
    /// The short seal at K+1, `ended_after = K`: the early warning came in
    /// data slice K ≤ M-2, and no data entry after it is written (W4).
    Short { ended_after: u32 },
}

impl Ending {
    /// `volumes.ended_after`: K on a short seal, NULL on a full one
    /// (`layout-session.md`, migration 038).
    pub fn recorded_ended_after(self) -> Option<u32> {
        match self {
            Ending::Full => None,
            Ending::Short { ended_after } => Some(ended_after),
        }
    }

    /// Where the seal goes on a Layout whose planned seal position is
    /// `planned`: M, or K+1.
    pub fn seal_position(self, planned: u32) -> u32 {
        match self {
            Ending::Full => planned,
            Ending::Short { ended_after } => ended_after + 1,
        }
    }

    /// The ending a catalog row records: `volumes.ended_after` (NULL is a
    /// full seal).
    fn from_recorded(ended_after: Option<i64>) -> Ending {
        match ended_after.and_then(|k| u32::try_from(k).ok()) {
            Some(ended_after) => Ending::Short { ended_after },
            None => Ending::Full,
        }
    }
}

/// Test support (#420): the embedded copy of a seal that keeps
/// `volume-format-v3.md` §5's rules S1-S5, for fixtures that put a seal on
/// a tape by hand: Files 0-2, File 3 (filled in), data slices from 4, through
/// `ended_after`. A 1.6.0 seal with an empty or inconsistent copy is
/// unparseable (rule S6), which is the unsealed signal, so a fixture that
/// means "sealed" needs one of these.
#[cfg(test)]
pub(crate) fn fixture_seal_files(ended_after: u32) -> Vec<layout::FrontIndexFile> {
    assert!(ended_after >= 4, "a data slice at 4 or after");
    (0..=ended_after as i32)
        .map(|position| layout::FrontIndexFile {
            position,
            type_label: match position {
                0 => "id_thunk",
                1 => "system_guide",
                2 => "restore_sh",
                3 => "front_index",
                _ => "data_slice",
            },
            size_bytes: Some(1000 + position as u64),
            sha256_encrypted: Some(format!("{position:064x}")),
        })
        .collect()
}

/// Test support (#420): a full 1.6.0 seal at `seal_position` (≥ 5) binding
/// `front_index_sha256`, over [`fixture_seal_files`]; unpadded bytes.
#[cfg(test)]
pub(crate) fn fixture_seal(label: &str, seal_position: u32, front_index_sha256: &str) -> Vec<u8> {
    fixture_seal_requiring(label, seal_position, front_index_sha256, layout::REQUIRES)
}

/// Test support: [`fixture_seal`] stating `features` in `requires` (a later
/// feature's fence; every Layout 3 tape states [`layout::REQUIRES`]).
#[cfg(test)]
pub(crate) fn fixture_seal_requiring(
    label: &str,
    seal_position: u32,
    front_index_sha256: &str,
    features: &[&str],
) -> Vec<u8> {
    let mut files = fixture_seal_files(seal_position - 1);
    files.push(layout::FrontIndexFile {
        position: seal_position as i32,
        type_label: "seal_marker",
        size_bytes: None,
        sha256_encrypted: None,
    });
    layout::generate_seal_marker_requiring(
        label,
        seal_position as i32 + 1,
        front_index_sha256,
        &files,
        features,
    )
    .into_bytes()
}

/// Test support (#420): a short 1.6.0 seal at `ended_after + 1` binding
/// `front_index_sha256`, over [`fixture_seal_files`]; unpadded bytes.
#[cfg(test)]
pub(crate) fn fixture_short_seal(
    label: &str,
    ended_after: u32,
    front_index_sha256: &str,
) -> Vec<u8> {
    fixture_short_seal_requiring(label, ended_after, front_index_sha256, layout::REQUIRES)
}

/// Test support: [`fixture_short_seal`] stating `features` in `requires` (a
/// later feature's fence).
#[cfg(test)]
pub(crate) fn fixture_short_seal_requiring(
    label: &str,
    ended_after: u32,
    front_index_sha256: &str,
    features: &[&str],
) -> Vec<u8> {
    layout::generate_short_seal_marker_requiring(
        label,
        ended_after as i32,
        front_index_sha256,
        &fixture_seal_files(ended_after),
        features,
    )
    .into_bytes()
}

// ── ValidatedLayout ──

/// A [`BuiltLayout`] that has passed `docs/design/layout-session.md`'s
/// validation predicate. Produced only by [`BuiltLayout::into_validated`];
/// its only operation is [`Self::plan`].
pub struct ValidatedLayout {
    built: BuiltLayout,
}

impl BuiltLayout {
    /// `BuiltLayout -> ValidatedLayout` (§9's `validate(keys, oracle)`).
    /// Runs the existing, already-tested `BuiltLayout::validate(keys, slice_check)`
    /// (tri-layer L1 — staged slices size-checked, full-hashed only under
    /// [`SliceCheck::FullHash`] — materialized-zone size/hash checks, key
    /// resolvability — `layout-session.md` validation points 2–3+5), then
    /// additionally cross-checks the Layout's on-tape total against a LIVE
    /// `store.capacity()` read.
    ///
    /// This live check is deliberately a NEW method rather than a change to
    /// `BuiltLayout::validate`'s signature: that method (T5b, already landed
    /// with ~10 tests) bakes capacity into the Layout's budget at `build()`
    /// time from `BuildInputs.usable_bytes` — the same config-derived number
    /// `store.capacity()` reports in normal use — so the live re-check is
    /// belt-and-suspenders, not a second independent source of truth. A
    /// store-capacity read failure does not itself fail validation (the
    /// baked-in-budget check above is the primary defense); only an actual
    /// shortfall does.
    pub fn into_validated(
        self,
        keys: &KeyAvailability,
        slice_check: SliceCheck,
        store: &mut dyn Store,
    ) -> std::result::Result<ValidatedLayout, Vec<LayoutError>> {
        let mut errs = Vec::new();
        if let Err(mut e) = self.validate(keys, slice_check) {
            errs.append(&mut e);
        }
        // The same gate as `validate`'s, against the live fill budget, so a
        // plan past the fill ceiling that the pre-flight accepted (ADR-0012
        // item 113) is not refused here.
        if let Ok(report) = store.capacity() {
            errs.extend(self.layout.capacity_errors_against(report.usable_bytes));
        }
        if errs.is_empty() {
            Ok(ValidatedLayout { built: self })
        } else {
            Err(errs)
        }
    }
}

// ── PlannedSession ──

/// `writes` rows 'planned' + `write_positions` 'pending' rows exist; nothing
/// has touched the store yet. Its only operation is [`Self::execute`].
pub struct PlannedSession {
    built: BuiltLayout,
    volume_id: i64,
    /// One (write_id, snapshot_id) pair per `BuildUnit` passed to `plan` —
    /// mirrors `write.rs`'s v1 `write_ids: Vec<(i64, i64)>` shape.
    write_ids: Vec<(i64, i64)>,
    /// `stage_slice_id -> write_id`, so `execute` knows which `writes` row's
    /// `write_positions` cursor row to update for each slice entry.
    slice_write_id: HashMap<i64, i64>,
    /// The drive's configured `post_warning_bytes`, for the
    /// `write_early_warning` event's wear record (#420). `None` (JSON
    /// `null`) unless [`Self::with_post_warning_bytes`] set it.
    post_warning_bytes: Option<u64>,
}

impl PlannedSession {
    /// The drive's `[[backends.lto]] post_warning_bytes`, in bytes, which the
    /// `write_early_warning` event records (`layout-session.md`, "The
    /// `write_early_warning` event"). The session has no `Config`; the
    /// command that opened the drive passes it.
    pub fn with_post_warning_bytes(self, post_warning_bytes: Option<u64>) -> Self {
        Self {
            post_warning_bytes,
            ..self
        }
    }
}

impl ValidatedLayout {
    /// `ValidatedLayout -> PlannedSession`. Inserts one `writes` row per unit
    /// in `units` (status 'planned'), all sharing `volume_id`, and one
    /// `write_positions` row per slice entry (status 'pending' — metadata
    /// files never get a cursor row, `write_positions.stage_slice_id` is
    /// NOT NULL by schema). Never called on resume: resume reuses the
    /// existing rows (`writes` has `UNIQUE(stage_set_id, volume_id)`).
    ///
    /// **One transaction (issue #401).** Every row lands, or none does: a
    /// failure partway used to leave a `planned` row behind, which then
    /// blocked the next `volume write` as an "unresolved write session".
    ///
    /// **A new attempt replaces an abandoned one (issue #401).** A volume
    /// whose earlier session ended `aborted` or `failed` before its seal was
    /// recorded (an end of tape, a tri-layer L2 mismatch, a plan cleared by
    /// `volume abort`) is written again from the beginning — that is what
    /// the operator documentation has always told the operator to do. The
    /// old attempt's rows used to make that impossible: `writes` is
    /// `UNIQUE(stage_set_id, volume_id)`, so the retry's own INSERT failed
    /// on them. They describe a recording the new session is about to
    /// overwrite from BOT and that no command can ever resume (an unsealed
    /// aborted session is never adopted, ADR-0012 2026-09-23), so they are
    /// deleted here, in this same transaction, with a `write_session_superseded`
    /// event saying which rows went; the abort itself stays recorded in the
    /// `write_aborted` event it already has. A volume's `writes` rows thus
    /// keep describing ONE session, which `rehydrate`, `adopt_aborted`,
    /// `volume abort` and `stage clean`'s guard all assume. Their frozen
    /// session directories are removed after the commit
    /// ([`supersede_abandoned_attempts`]).
    pub fn plan(
        self,
        conn: &Connection,
        volume_id: i64,
        units: &[BuildUnit],
    ) -> Result<PlannedSession> {
        // The frozen staging directory is recorded here, and only here
        // (migration 006, issue #25): plan is the sole `writes`-row writer,
        // and after a process restart this path is the ONLY way back to the
        // materialized zones a resume must re-hash rather than regenerate.
        let session_dir = self.built.session_dir.to_string_lossy().to_string();
        let entries = &self.built.layout.entries;
        let (write_ids, slice_write_id, superseded_dirs) =
            busy::retry(BusyPolicy::DEFAULT, "a write session's plan", || {
                let tx = busy::immediate_tx(conn)?;
                let superseded_dirs = supersede_abandoned_attempts(&tx, volume_id)?;
                let (write_ids, slice_write_id) =
                    insert_plan_rows(&tx, volume_id, units, entries, &session_dir)?;
                tx.commit()?;
                Ok((write_ids, slice_write_id, superseded_dirs))
            })?;

        // After the commit, never before: a directory removed for rows a
        // rollback then kept would strand them (the DB-then-filesystem order
        // `staging::clean` documents). Best-effort — a directory that cannot
        // be removed is an orphan `stage clean --force` reclaims, never a
        // reason to fail a write whose rows are already committed.
        for dir in superseded_dirs {
            if dir == session_dir {
                continue;
            }
            let path = Path::new(&dir);
            if path.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(path) {
                    tracing::warn!(
                        dir = %path.display(),
                        error = %e,
                        "could not remove a superseded write session's staging directory"
                    );
                }
            }
        }

        Ok(PlannedSession {
            built: self.built,
            volume_id,
            write_ids,
            slice_write_id,
            post_warning_bytes: None,
        })
    }
}

/// `plan`'s rows: one `writes` row per unit and one `write_positions` row
/// per slice entry, on `tx`. Returns the `(write_id, snapshot_id)` pairs and
/// the `stage_slice_id -> write_id` map the session carries.
#[allow(clippy::type_complexity)]
fn insert_plan_rows(
    tx: &Connection,
    volume_id: i64,
    units: &[BuildUnit],
    entries: &[LayoutEntry],
    session_dir: &str,
) -> Result<(Vec<(i64, i64)>, HashMap<i64, i64>)> {
    let mut write_ids = Vec::with_capacity(units.len());
    let mut slice_write_id = HashMap::new();
    for u in units {
        tx.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, session_dir)
             VALUES (?1, ?2, ?3, 'planned', ?4)",
            params![u.stage_set_id, u.snapshot_id, volume_id, session_dir],
        )?;
        let write_id = tx.last_insert_rowid();
        write_ids.push((write_id, u.snapshot_id));
        for slice in &u.slices {
            slice_write_id.insert(slice.slice_id, write_id);
        }
    }

    for entry in entries {
        if let ZoneKind::Slice { stage_slice_id } = entry.kind {
            let write_id = *slice_write_id.get(&stage_slice_id).ok_or_else(|| {
                TapectlError::Other(format!(
                    "plan: no unit in `units` owns staged slice {stage_slice_id} \
                     (Layout position {})",
                    entry.position
                ))
            })?;
            tx.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (?1, ?2, ?3, 'pending')",
                params![write_id, stage_slice_id, entry.position.to_string()],
            )?;
        }
    }
    Ok((write_ids, slice_write_id))
}

/// Delete the `writes` rows (and their `write_positions`) of every earlier
/// session on `volume_id` that ended `aborted` or `failed` before its seal
/// was recorded, inside `plan`'s transaction (issue #401). Returns the
/// session directories those rows named that no remaining row names, for
/// `plan` to remove once the transaction commits.
///
/// Does nothing when the volume's seal is recorded: such an `aborted`
/// session is the one `volume resume` may adopt for re-confirmation
/// (ADR-0012's 2026-09-23 amendment, #280), and a sealed volume is never
/// planned again anyway — `volume write` refuses it first.
///
/// Refuses, changing nothing, if a `verification_results` row points at
/// one of those positions: the rows are then evidence about the medium, not
/// leftovers of an abandoned attempt, and only a person should decide what
/// becomes of them.
fn supersede_abandoned_attempts(tx: &Connection, volume_id: i64) -> Result<Vec<String>> {
    let (label, sealed): (String, bool) = tx.query_row(
        "SELECT label, sealed_at IS NOT NULL FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if sealed {
        return Ok(Vec::new());
    }
    let rows: Vec<(i64, String, Option<String>)> = tx
        .prepare(
            "SELECT id, status, session_dir FROM writes
             WHERE volume_id = ?1 AND status IN ('aborted', 'failed')
             ORDER BY id",
        )?
        .query_map(params![volume_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let ids = rows
        .iter()
        .map(|(id, _, _)| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    // `ids` is integers this function just read, never input.
    let evidence: i64 = tx.query_row(
        &format!(
            "SELECT COUNT(*) FROM verification_results vr
             JOIN write_positions wp ON wp.id = vr.write_position_id
             WHERE wp.write_id IN ({ids})"
        ),
        [],
        |r| r.get(0),
    )?;
    if evidence > 0 {
        return Err(TapectlError::Other(format!(
            "volume \"{label}\": cannot start a new write session — its earlier, abandoned \
             session (writes row(s) {ids}) has {evidence} verification result(s) recorded \
             against its positions, so those rows are evidence about this cartridge and \
             tapectl will not delete them to make room. Nothing was changed. Inspect them \
             (`verification_results`, `write_positions` with write_id in {ids}) before \
             writing this volume again."
        )));
    }

    tx.execute(
        &format!("DELETE FROM write_positions WHERE write_id IN ({ids})"),
        [],
    )?;
    tx.execute(&format!("DELETE FROM writes WHERE id IN ({ids})"), [])?;
    // Review 15 B1-3: what the abandoned attempt recorded of Logical Block
    // Protection was of a session that is gone; the new one records its own
    // and is not merged into it.
    tx.execute(
        "UPDATE volumes SET write_lbp = NULL, write_lbp_note = NULL WHERE id = ?1",
        params![volume_id],
    )?;

    let mut dirs: Vec<String> = rows.iter().filter_map(|(_, _, d)| d.clone()).collect();
    dirs.sort();
    dirs.dedup();
    let statuses = rows
        .iter()
        .map(|(id, status, _)| format!("{id} {status}"))
        .collect::<Vec<_>>()
        .join(", ");
    crate::db::events::log_event(
        tx,
        "volume",
        volume_id,
        Some(&label),
        "write_session_superseded",
        None,
        None,
        None,
        Some(&format!(
            "a new write session replaces an earlier unsealed attempt that ended aborted or \
             failed; its writes rows ({statuses}) and their write_positions were removed; \
             session dir(s): {}",
            if dirs.is_empty() {
                "none recorded".to_string()
            } else {
                dirs.join(", ")
            }
        )),
        None,
    )?;

    let mut orphaned = Vec::new();
    for dir in dirs {
        let still_named: i64 = tx.query_row(
            "SELECT COUNT(*) FROM writes WHERE session_dir = ?1",
            params![dir],
            |r| r.get(0),
        )?;
        if still_named == 0 {
            orphaned.push(dir);
        }
    }
    Ok(orphaned)
}

// ── Executing / ReadyToSeal / Interrupted / Aborted ──

/// What `execute` (fresh) ended with.
pub enum ExecuteOutcome {
    Ready(ReadyToSeal),
    Interrupted(InterruptedSession),
    Aborted(AbortedSession),
}

/// What `resume` ended with — everything `ExecuteOutcome` can, plus
/// `Quarantined` (the File-0 identity check found a divergent tape) and
/// `Confirming` (ADR-0012's 2026-09-21 amendment, issues #260/#267):
/// `check_tape_contact` found the tape already sealed exactly where THIS
/// session left it — File 0's identity matches, the recorded seal position
/// agrees with this session's own Layout, and that position is the tape's
/// own File-0 pointer, none of the three inferred (see
/// `resume_reconfirm_eligible`). `seal()` must NEVER run on this path
/// (sacred invariant 1) — the tape is already sealed; resume re-enters
/// `confirm` directly on the `SealedPending` it already is. A seal this
/// tapectl must not interpret, where File 0's identity and seal pointer
/// match, is neither: the resume refuses with an error (#649 P5), as it does
/// a matching File 0 stating such a requirement (#649 P4).
pub enum ResumeOutcome {
    Ready(ReadyToSeal),
    Interrupted(InterruptedSession),
    Aborted(AbortedSession),
    Quarantined(QuarantinedSession),
    Confirming(SealedPending),
}

impl From<ExecuteOutcome> for ResumeOutcome {
    fn from(o: ExecuteOutcome) -> Self {
        match o {
            ExecuteOutcome::Ready(r) => ResumeOutcome::Ready(r),
            ExecuteOutcome::Interrupted(i) => ResumeOutcome::Interrupted(i),
            ExecuteOutcome::Aborted(a) => ResumeOutcome::Aborted(a),
        }
    }
}

/// Every non-seal entry executed successfully. Its only operation is
/// [`Self::seal`] — no code path outside `seal` can ever write a
/// `SealMarker` entry (sacred invariant 1).
pub struct ReadyToSeal {
    built: BuiltLayout,
    volume_id: i64,
    write_ids: Vec<(i64, i64)>,
    /// Which seal [`Self::seal`] writes: full at M, or short at K+1.
    ending: Ending,
    /// The drive's early warning came in a data slice (W4's first two
    /// cases): the confirm reads back the entry at `ended_after` and the
    /// seal under every tier (§5.2 W9, ADR-0012 item 114).
    warning_in_data: bool,
    /// This run already spent item 174's one retry after a write the drive
    /// refused with Logical Block Protection armed (#388).
    lbp_retried: bool,
    /// The first tape file this run's store wrote, or was to write: a
    /// refusal can only be in a file from here to the seal.
    run_first_position: u32,
}

impl ReadyToSeal {
    /// The seal this session will write.
    pub fn ending(&self) -> Ending {
        self.ending
    }
}

// ── what the write asked for past its seal (ADR-0012 item 215) ──

/// The file in a write session's directory that records what the write asked
/// for once its tape is sealed ([`WriteIntent`]). It sits beside the frozen
/// Layout (`build::LAYOUT_SIDECAR`), and like it is a staging-side file: never
/// a `LayoutEntry`, never on the medium, and removed with the directory. A
/// session directory written before tapectl 1.9.0 has none.
pub const WRITE_INTENT_FILE: &str = "write-intent.json";

/// What a write asked for once its tape is sealed (ADR-0012 item 215):
/// `volume write`'s `--full-confirm`, `--move-to`, `--for-location`,
/// `--keep-staging` and `--keep-staging-for-locations`; and the one waiver
/// its validation took, `--allow-missing-escrow` (W1, ADR-0012 item 347
/// Q15), which a resume's revalidation applies as the write did. The write
/// records it in its session directory before any byte reaches the tape
/// ([`Self::record`]), so a stop at any point leaves it, and `volume resume`
/// reads it back ([`InterruptedSession::recorded_intent`]) and keeps it.
///
/// Missing keys read as off (`serde(default)`), so the record can gain a key
/// without a resume misreading an older one; the waiver is written only when
/// it is on, so a record without it is the bytes it always was.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WriteIntent {
    /// `--full-confirm`: the confirm reads every file back.
    pub full_confirm: bool,
    /// Where the tape is moved once it is sealed and confirmed: `--move-to
    /// Y`'s Y, or X under `--for-location X`.
    pub move_to: Option<String>,
    /// `--for-location X`. Its selection is frozen in the Layout; what a
    /// resume keeps of it is the move to X.
    pub for_location: Option<String>,
    /// `--keep-staging`: the staged slices stay after the copy.
    pub keep_staging: bool,
    /// `--keep-staging-for-locations`: the staging is released only once
    /// every per-location copy target is met.
    pub keep_staging_for_locations: bool,
    /// `--allow-missing-escrow`: a staged set the escrow key cannot open is
    /// written anyway (`docs/design-errata.md` §2.16, ADR-0005). Not a
    /// post-seal step: the resume's revalidation waives what the write's
    /// validation waived.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_missing_escrow: bool,
}

impl WriteIntent {
    /// Record this intent in `session_dir`, flushed to the disk before it
    /// returns: the caller writes the tape only after.
    pub fn record(&self, session_dir: &Path) -> Result<()> {
        use std::io::Write as _;
        let path = session_dir.join(WRITE_INTENT_FILE);
        let unwritten = |e: &dyn std::fmt::Display| {
            TapectlError::Other(format!(
                "cannot record the write's intent at {}: {e}",
                path.display()
            ))
        };
        let json = serde_json::to_vec_pretty(self).map_err(|e| unwritten(&e))?;
        let mut file = std::fs::File::create(&path).map_err(|e| unwritten(&e))?;
        file.write_all(&json).map_err(|e| unwritten(&e))?;
        // Review 15 X2-3: the directory entry too, or a crash can keep the
        // file's bytes and lose its name, and a resume finds no intent.
        crate::staging::make_durable(&file, &path).map_err(|e| unwritten(&e))?;
        Ok(())
    }

    /// The intent recorded in `session_dir`, or `None` when there is none (a
    /// session directory written before tapectl 1.9.0). A file that is there
    /// and does not read is an error naming it, never `None`: a resume that
    /// guessed could run a shorter confirm than the write asked for.
    pub fn read(session_dir: &Path) -> Result<Option<Self>> {
        let path = session_dir.join(WRITE_INTENT_FILE);
        let unreadable = |e: &dyn std::fmt::Display| {
            TapectlError::Other(format!(
                "the write intent recorded with its session at {} cannot be read: {e}",
                path.display()
            ))
        };
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| unreadable(&e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(unreadable(&e)),
        }
    }

    /// The flags this intent stands for, as `volume write` takes them, in
    /// one order: `--full-confirm`, then `--for-location X` or `--move-to
    /// Y`, then the staging flag, then `--allow-missing-escrow`. Empty when
    /// it asks for nothing a bare `volume resume` would not do.
    pub fn flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if self.full_confirm {
            flags.push("--full-confirm".to_string());
        }
        match (&self.for_location, &self.move_to) {
            (Some(x), Some(to)) if to.trim() != x.trim() => {
                flags.push(format!(
                    "--for-location {}",
                    crate::unit::shell_word(x.trim())
                ));
                flags.push(format!("--move-to {}", crate::unit::shell_word(to.trim())));
            }
            (Some(x), _) => flags.push(format!(
                "--for-location {}",
                crate::unit::shell_word(x.trim())
            )),
            (None, Some(to)) => {
                flags.push(format!("--move-to {}", crate::unit::shell_word(to.trim())))
            }
            (None, None) => {}
        }
        if self.keep_staging {
            flags.push("--keep-staging".to_string());
        }
        if self.keep_staging_for_locations {
            flags.push("--keep-staging-for-locations".to_string());
        }
        if self.allow_missing_escrow {
            flags.push("--allow-missing-escrow".to_string());
        }
        flags
    }
}

/// SIGINT (or a startup-sweep-detected crash) stopped execution between
/// entries — or, since ADR-0012's 2026-09-23 amendment (#280), an `aborted`
/// session with a recorded seal that [`Self::adopt_aborted`] picked up for
/// re-confirmation. Resumable: its only operation is [`Self::resume`].
pub struct InterruptedSession {
    built: BuiltLayout,
    volume_id: i64,
    write_ids: Vec<(i64, i64)>,
    slice_write_id: HashMap<i64, i64>,
    /// True only for a session [`Self::adopt_aborted`] picked up (ADR-0012's
    /// 2026-09-23 amendment, #280). Such a session's seal is recorded, so
    /// `resume_checking` can only re-enter `confirm` or quarantine; this flag
    /// turns any path that would reach the write phase into a hard refusal
    /// rather than trusting that it is unreachable (ADR-0003).
    adopted_from_aborted: bool,
    /// Why execution stopped, when it was not SIGINT: a staged file or the
    /// drive failed mid-write (issue #408). `None` for an interrupt and for
    /// a session rehydrated from the catalog.
    reason: Option<String>,
    /// What the catalog records of this session's ending (#420), read by
    /// [`Self::rehydrate`]: `volumes.ended_after`, and the `ended_after` (K)
    /// of the latest `write_early_warning` event at or after the session
    /// started. Both `None` on a session `run_entries` handed back, which
    /// stops only before a warning.
    recorded: RecordedEnding,
    /// The drive's `post_warning_bytes`, for a warning met while resuming.
    post_warning_bytes: Option<u64>,
}

/// What the catalog says about how a session ended (#420,
/// `layout-session.md` "Resume after a crash past the warning").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RecordedEnding {
    /// `volumes.ended_after`: set only with a short seal's `sealed_at`.
    ended_after: Option<i64>,
    /// The `write_early_warning` event's K: the ending was decided.
    warning_at: Option<u32>,
    /// A `write_lbp_refusal` event is on the volume after that warning
    /// event (#531): item 174's retry may have left a file at or before K
    /// not whole after the warning was recorded, so the medium alone does
    /// not say where the seal may go.
    refusal_after_warning: bool,
}

/// Terminal, not resumable: the tape is not a copy
/// (`docs/design/layout-session.md`'s Aborted row). No further operations —
/// the operator reloads a fresh cartridge and re-plans from scratch.
pub struct AbortedSession {
    pub volume_id: i64,
    pub reason: String,
}

/// Why a session ended quarantined: either the sealed tape failed the
/// confirm chain walk (structured [`Evidence`]), or resume's File-0 identity
/// check found this isn't the same tape
/// (`docs/design/layout-session.md`: "mismatch = divergence = quarantine,
/// not overwrite"). These are different kinds of evidence — a chain walk
/// report vs. a label/uuid disagreement vs. an already-sealed tape — so they
/// are not forced into the same shape.
#[derive(Debug)]
pub enum QuarantineReason {
    ConfirmFailed(Evidence),
    IdentityMismatch {
        expected_label: String,
        expected_uuid: String,
        /// `None` if File 0 was present but did not even parse as a valid
        /// ID thunk (still a mismatch — never overwrite on ambiguity).
        found: Option<format::IdThunkIdentity>,
    },
    /// Resume found a volume of another layout (a tapectl one) where this session
    /// wrote its File 0 (`volume-format-v3.md` §7.6; ADR-0012 item 269;
    /// #586). The divergence is the same as an identity mismatch's, but what
    /// File 0 said is known: its layout and label, which the event keeps.
    OtherLayout {
        expected_label: String,
        expected_uuid: String,
        other: format::OtherLayout,
    },
    /// Resume found a parseable seal marker at the tape's last position, and
    /// [`resume_reconfirm_eligible`] found at least one of its three
    /// conditions did not hold (ADR-0012's 2026-09-21 amendment, issues
    /// #260/#267): either this isn't genuinely the same tape/position this
    /// session left behind, or that could not be verified against the
    /// tape's own File-0 pointer. Sealed volumes are immutable (ADR-0003 —
    /// there is no append), so resuming would risk rewriting a finished
    /// tape, and the session refuses. The catalog and the tape disagree
    /// about this volume's state, which is a divergence (ADR-0001) — hence
    /// quarantine rather than a plain abort. (When all three conditions DO
    /// hold, resume does not reach this variant at all — it re-enters
    /// `confirm` instead via `ResumeOutcome::Confirming`.)
    AlreadySealed {
        seal_position: u32,
    },
}

/// Terminal: the catalog quarantines the volume, but the tape itself is
/// physically immutable — the evidence of quarantine is recomputable by
/// anyone from the tape (`v2-open-questions.md` §2.6). No further
/// operations.
pub struct QuarantinedSession {
    pub volume_id: i64,
    pub label: String,
    pub reason: QuarantineReason,
}

/// Terminal success: confirm passed, `writes`/`snapshots`/`volumes` flipped
/// in one transaction. No further operations.
pub struct SealedSession {
    pub volume_id: i64,
    pub label: String,
    /// How the tape ended (#420).
    pub ending: Ending,
    /// The units planned and not written, by name, in plan order: on a short
    /// seal, every unit planned after the one the early warning interrupted,
    /// none of whose slices reached the tape (item 288:
    /// their rows are deleted, and their slices stay staged). Empty on a full
    /// seal.
    pub unwritten_units: Vec<String>,
    /// The units whose rows the pass made `range`, in plan order, each with
    /// the slices this tape holds (#478, ADR-0012 items 121 and 288;
    /// `layout-session.md`, "Confirm of a short ending"): a unit with some,
    /// not all, of its stage set's slices on this tape. On a short seal the
    /// unit the early warning ended inside; on either ending a range that
    /// continues one.
    pub range_units: Vec<RangeUnit>,
}

/// A unit this tape holds as a range (CONTEXT.md "Range"): the unbroken
/// stretch of its stage set's slices that are `written` here, at or before
/// `ended_after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeUnit {
    /// The unit's name.
    pub unit: String,
    /// The lowest slice number of the range (1-based).
    pub first_slice: i64,
    /// The highest slice number of the range.
    pub last_slice: i64,
}

impl RangeUnit {
    /// `name (slices F-L)`, or `name (slice F)` for a range of one.
    fn describe(&self) -> String {
        if self.first_slice == self.last_slice {
            format!("{} (slice {})", self.unit, self.first_slice)
        } else {
            format!(
                "{} (slices {}-{})",
                self.unit, self.first_slice, self.last_slice
            )
        }
    }
}

impl SealedSession {
    /// What the operator is told after a short seal (`layout-session.md`,
    /// "After a short seal"): where the tape ended, each unit it holds as a
    /// range with the slices it holds, each unit planned and not written, and
    /// the command that continues them (ADR-0012 item 288). `None` on a full
    /// seal. A short seal is a success: the command exits 0.
    pub fn short_ending_report(&self) -> Option<String> {
        let Ending::Short { ended_after } = self.ending else {
            return None;
        };
        let mut report = format!(
            "volume \"{label}\" sealed short: the drive's early warning came in tape file \
             {ended_after}, so the tape ends after it.",
            label = self.label,
        );
        if self.range_units.is_empty() {
            report.push_str(" Every unit wholly before it is on this tape and counts as a copy.");
        } else {
            // A range, an owed run included, is not a copy on its own
            // (volume-format-v3.md §5.3; ADR-0012 item 127).
            let ranges: Vec<String> = self.range_units.iter().map(RangeUnit::describe).collect();
            report.push_str(&format!(
                " Every other unit wholly before it is on this tape and counts as a copy; a unit \
                 held as a range counts no copy on its own. Held here as a range, the rest of \
                 each still staged: {}.",
                ranges.join(", ")
            ));
        }
        if !self.unwritten_units.is_empty() {
            report.push_str(&format!(
                " Planned and not written (still staged): {}.",
                self.unwritten_units.join(", ")
            ));
        }
        report.push_str(
            " An ordinary `tapectl volume write <label>` onto another cartridge of the same \
             generation continues them (`--init` initialises a new one).",
        );
        Some(report)
    }

    /// The `write_completed` event's `details` (#420, #478;
    /// `layout-session.md` "Confirm of a short ending": the event names the
    /// short ending and the units planned and not written, and the range
    /// units with their slice ranges). A short seal: `{"ending": "short",
    /// "ended_after": K, "unwritten_units": [..]}`, with `"range_units": [{"unit", "first_slice",
    /// "last_slice"}, ..]` after it when the tape holds a range. A full seal
    /// with a range: `{"ending": "full", "range_units": [..]}`. `None` on a
    /// full seal with no range, whose event is what it was before 1.6.0; a
    /// session with no write that may span gives exactly 1.6.0's details.
    pub fn write_completed_details(&self) -> Option<String> {
        let ranges = || -> serde_json::Value {
            self.range_units
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "unit": r.unit,
                        "first_slice": r.first_slice,
                        "last_slice": r.last_slice,
                    })
                })
                .collect()
        };
        let mut details = match self.ending {
            Ending::Short { ended_after } => serde_json::json!({
                "ending": "short",
                "ended_after": ended_after,
                "unwritten_units": self.unwritten_units,
            }),
            Ending::Full if self.range_units.is_empty() => return None,
            Ending::Full => serde_json::json!({ "ending": "full" }),
        };
        if !self.range_units.is_empty() {
            details["range_units"] = ranges();
        }
        Some(details.to_string())
    }
}

/// Confirm's readback did not succeed, but nothing it saw proves the medium
/// itself is bad (`Evidence::proves_medium_bad` is false — drive/transport
/// evidence only, e.g. `MismatchKind::ContentUnreadable`). ADR-0012's
/// 2026-09-18 amendment (issues #260/#267): sealing here would assert a
/// durability claim confirm never verified (ADR-0001), and quarantining
/// would condemn a tape that may well be sound. Neither `volumes.status` nor
/// `observed_condition` is touched — nothing was learned about the medium —
/// and `writes` rows are moved to `interrupted` (not `aborted`) so
/// `tapectl volume resume` can pick the session back up and re-enter
/// `confirm` (confirm is idempotent and the tape is physically unchanged by
/// a failed read). Terminal for THIS confirm attempt only, not for the
/// session.
pub struct InconclusiveSession {
    pub volume_id: i64,
    pub label: String,
    pub evidence: Evidence,
}

/// What `confirm` ended with. Three outcomes, not two (ADR-0012's 2026-09-18
/// amendment, issues #260/#267) — `Evidence::proves_medium_bad` decides
/// which of the last two applies: true => `Quarantined`, false =>
/// `Inconclusive`. Matched exhaustively with no wildcard arm on purpose,
/// same discipline as `MismatchKind::proves_medium_bad`'s own match: an
/// eighth outcome is a decision this ADR makes, never a default.
pub enum ConfirmOutcome {
    Sealed(SealedSession),
    Inconclusive(InconclusiveSession),
    Quarantined(QuarantinedSession),
}

// ── shared contact check (File 0 + seal marker) — issue #27 ──

/// What [`contact_report`] found. Carries no side effects (no
/// `Connection`, no DB writes) — every caller decides for itself what an
/// outcome means: `InterruptedSession::resume_checking` maps it onto its
/// existing quarantine bookkeeping (below); the fresh-write path
/// (`write::check_fresh_write_contact`) maps it onto a plain refusal, since
/// a wrong cartridge loaded for a fresh write means the operator grabbed the
/// wrong tape — it says nothing about the not-yet-written logical volume
/// itself having diverged from anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactOutcome {
    /// File 0 unreadable AND the medium proved blank: end of data at the
    /// beginning of the tape ([`Store::blank_at_bot`], issue #400). For
    /// resume this is a session crashed before File 0 ever landed; for a
    /// fresh write it is the ordinary shape of a blank cartridge. Either
    /// way: safe to (re)write from BOT.
    Blank,
    /// File 0 could not be read, and nothing proved the medium blank (issue
    /// #400). st fails a read at BOT with the same EIO for a blank tape, a
    /// medium error on a recorded tape — a live sealed volume on a drive
    /// that needs cleaning — and a tape written in another block size, so
    /// the error alone is no consent to write (ADR-0003 fails closed): the
    /// fresh-write path refuses unless `--force`, resume refuses and leaves
    /// the session to be resumed again.
    FileZeroUnreadable { error: String },
    /// File 0 parsed and its identity matches `expected_label`/`expected_uuid`,
    /// and nothing parseable was found at the seal positions (File 0's own
    /// pointer and, when given, the caller's) -- each either read and not a
    /// seal marker, or positively past the end of data (issue #460). A write
    /// or a resume continues only once File 0 also passes
    /// [`crate::volume::format::check_id_thunk_readable`] (§1.2 rule 1): both
    /// callers ask it of [`ContactFacts::file0`] before going on (#649 P4,
    /// ADR-0012 item 345).
    Matches,
    /// File 0 parsed but disagrees with the expected identity, or was
    /// readable yet failed to parse at all (ambiguous is treated as a
    /// mismatch — never overwrite on ambiguity).
    IdentityMismatch {
        found: Option<format::IdThunkIdentity>,
    },
    /// File 0 was readable but EMPTY: zero bytes before its filemark — a
    /// filemark at BOT (issue #327; `mt rewind; mt weof 1` produces it). It
    /// identifies no volume and is not corrupt, so it must not be reported
    /// as either; but it is not provably blank either (a blank tape's File
    /// 0 read fails, [`Self::Blank`]), so every caller treats it exactly as
    /// it treats [`Self::IdentityMismatch`]: the fresh-write path refuses
    /// without `--force` (ADR-0003 fails closed), resume quarantines.
    EmptyFileZero,
    /// The seal-marker position parsed as a seal marker: this tape already
    /// holds a SEALED volume (ADR-0003 — sealed volumes are immutable,
    /// there is no append).
    AlreadySealed { seal_position: u32 },
    /// A seal position could not be read, and the medium does not show that
    /// it ends before that position (issue #460). A failed read is "no seal"
    /// only on positive evidence that there is no file there
    /// ([`Store::eod_at_or_before`]); anything else may be a SEALED volume
    /// the drive cannot read just now, so no caller treats it as absent:
    /// the fresh-write path refuses, `--force` included (the same
    /// ADR-0003 reasoning as [`Self::AlreadySealed`]); resume re-enters
    /// confirm if the seal is RECORDED and otherwise refuses, writing
    /// nothing. `position` is where it was read: File 0's own seal
    /// pointer, or the caller's.
    SealUnreadable { position: u32, error: String },
    /// File 0 is a tapectl ID thunk whose layout is not 3
    /// (`volume-format-v3.md` §7.6; ADR-0012 item 269; #560): a Layout 1 or 2
    /// tape, or one of a later layout. Only File 0's label and layout were
    /// read: no seal, index or envelope of that layout is parsed, so no
    /// caller can learn from this whether the tape is sealed. It is a
    /// tapectl-written volume, never "not written by tapectl", never a plain
    /// mismatch `--force` may overwrite: the way past it is `cartridge
    /// erase` and the typed label.
    OtherLayout(format::OtherLayout),
}

/// [`contact_report`]'s outcome alone, without the facts it read: the shape
/// the tests and the integration suite read. Production asks
/// `contact_report` itself (review 15 PR2-1: this doc used to describe the
/// algorithm as if this were the check production runs).
pub fn check_tape_contact(
    store: &mut dyn Store,
    expected_label: &str,
    expected_uuid: &str,
    seal_position: Option<u32>,
) -> ContactOutcome {
    contact_report(store, expected_label, expected_uuid, seal_position).0
}

/// What one contact read off the tape, beside [`contact_report`]'s
/// outcome (issue #403) — so a caller that must re-derive a decision from
/// the tape's own facts ([`resume_reconfirm_eligible`]) does it from these
/// reads instead of rewinding and reading File 0 and the seal again, and
/// `confirm` can start from the seal bytes already in hand.
#[derive(Debug, Default)]
pub(crate) struct ContactFacts {
    /// File 0's bytes as read (block-padded), when File 0 was read and was
    /// not oversized — kept so `cartridge erase` can report the rest of what
    /// File 0 says without reading it a second time.
    file0: Option<Vec<u8>>,
    /// File 0's identity, when File 0 was read and parsed.
    identity: Option<format::IdThunkIdentity>,
    /// File 0's own `[layout] seal_marker` pointer, when it parsed.
    seal_pointer: Option<i64>,
    /// Every PLANNED seal position probed, and what the tape map found for
    /// it by rule 6 ([`tape_map::SealFind`]: the planned position, or the
    /// last file on a medium that ends before it, and what was read there).
    /// Each planned position is located at most once per contact.
    seal_reads: HashMap<u32, tape_map::SealFind>,
}

/// [`ContactFacts::probe_seal`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SealProbe {
    /// A seal marker that `volume-format-v3.md` §1.2 rule 6 accepts is at
    /// `position`: the planned one, or K+1 on a tape that ended early.
    Parses { position: u32 },
    /// There is none, and positively so.
    Absent,
    /// The file at `position` could not be read, and the tape is not shown
    /// to end before it.
    Unreadable { position: u32, error: String },
}

impl ContactFacts {
    /// Whether the tape holds a seal marker for the PLANNED seal position
    /// `planned` -- locating it only the first time it is asked about
    /// (issue #403: resume used to read the same seal position up to three
    /// times, each a long locate).
    ///
    /// The seal is found by `volume-format-v3.md` §1.2 rule 6
    /// ([`tape_map::find_seal`], #420): at `planned`, or, when the medium
    /// ends before it, as the last file on the medium. Before 1.6.0 END OF
    /// DATA at `planned` read as "no seal", so a cartridge sealed short (its
    /// seal at K+1, before the planned M) looked unsealed and `volume write
    /// --force` could overwrite it (ADR-0003). A seal before `planned`
    /// counts only as rule 6 accepts it ([`tape_map::accepts`]).
    ///
    /// A failed read is [`SealProbe::Absent`] only on positive evidence
    /// (issue #460): the medium is blank at BOT (`medium_blank`, already
    /// proved by the caller: [`tape_map::find_seal_on_a_blank_medium`]), or
    /// it holds no file at all. Any other failure is
    /// [`SealProbe::Unreadable`]; before #460 every failure read as "no
    /// seal", which is right for a blank tape (its positions do not read)
    /// and wrong for a sealed one whose seal does not.
    fn probe_seal(
        &mut self,
        store: &mut dyn Store,
        planned: u32,
        medium_blank: Option<&tape_map::BlankAtBot>,
    ) -> SealProbe {
        let find = self.seal_reads.entry(planned).or_insert_with(|| {
            if let Some(blank) = medium_blank {
                tape_map::find_seal_on_a_blank_medium(store, planned, blank)
            } else {
                tape_map::find_seal(store, planned)
            }
        });
        match &find.location {
            SealLocation::File { position, .. } => match find.accepted() {
                Some(_) => SealProbe::Parses {
                    position: *position,
                },
                None => SealProbe::Absent,
            },
            // Bounded (issue #400): an oversized file is no seal.
            SealLocation::Oversized { .. } | SealLocation::Absent => SealProbe::Absent,
            SealLocation::Unreadable { position, error } => SealProbe::Unreadable {
                position: *position,
                error: error.clone(),
            },
        }
    }

    /// The seal located for the planned position `planned`, when it parses
    /// and rule 6 accepts it ([`tape_map::accepts`]): where it is, and what
    /// it says.
    fn accepted_seal(&self, planned: u32) -> Option<(u32, format::ParsedSeal)> {
        self.seal_reads.get(&planned)?.accepted()
    }

    /// The bytes this contact read at tape position `position`, if it read
    /// them there.
    pub(crate) fn seal_bytes(&self, position: u32) -> Option<Vec<u8>> {
        self.seal_reads
            .values()
            .find_map(|find| match &find.location {
                SealLocation::File {
                    position: at,
                    bytes,
                } if *at == position => Some(bytes.clone()),
                _ => None,
            })
    }

    /// File 0's bytes, when this contact read them (not oversized).
    pub(crate) fn file0(&self) -> Option<&[u8]> {
        self.file0.as_deref()
    }
}

/// The one check both [`InterruptedSession::resume_checking`] and the
/// fresh-write path (`write::volume_init`/`write::volume_write`, issue #27)
/// run before ever executing an entry — `docs/design/layout-session.md`'s
/// Resume rule: "rewind, read file 0, require ID-thunk identity match (label
/// and uuid) — mismatch = divergence = quarantine, not overwrite," plus the
/// seal-marker absence check that follows it ("The absent seal marker
/// confirms the tape is legitimately unsealed"). Factored out so the two
/// call sites cannot drift apart — this is the algorithm, not a description
/// of it.
///
/// `seal_position` is the tape position to probe for a seal marker, if the
/// caller has one to check: `resume_checking` and `volume_write` always
/// pass `Some` (they hold a real [`BuiltLayout`] with a known seal-marker
/// entry); `volume_init` has no Layout yet (no staged units — only a label
/// and a freshly generated candidate uuid) and passes `None`. This loses
/// nothing in practice: the only way this function would ever reach a
/// *matching*-identity seal check is if the tape's File 0 already carried
/// the caller's own `expected_uuid` — impossible for `volume_init`, whose
/// uuid is always freshly generated. Any tape `volume_init` is about to
/// stamp that already has a parseable File 0 therefore already refuses via
/// `IdentityMismatch`, sealed or not.
///
/// The two probes are independent: the seal-marker check runs whether or
/// not File 0 was readable (a File-0-unreadable-but-sealed-tail tape is
/// exactly the front/tail damage asymmetry `volume-format-v3.md` §5 designs
/// for), but not if File 0 was readable and already mismatched (no need —
/// that already refuses).
///
/// A seal position that cannot be READ is not an absent seal (issue #460).
/// "No seal here" needs positive evidence -- the file was read and is not a
/// seal marker, or the medium itself shows it ends before the position
/// ([`Store::eod_at_or_before`]), or it is blank at BOT. A read that fails
/// any other way is [`ContactOutcome::SealUnreadable`], returned before the
/// identity is weighed: the tape may carry a sealed volume the drive cannot
/// read just now, and nothing about a read that did not succeed is a
/// finding about the medium. (ADR-0012's 2026-09-21 "deliberate and correct
/// for a fresh write" conflation held only where the tape is blank there.)
///
/// Returns the outcome with the facts it read.
pub(crate) fn contact_report(
    store: &mut dyn Store,
    expected_label: &str,
    expected_uuid: &str,
    seal_position: Option<u32>,
) -> (ContactOutcome, ContactFacts) {
    let mut facts = ContactFacts::default();
    // Bounded (issue #400): File 0 is one block by construction. A file
    // there larger than `SMALL_FILE_CAP` is not an ID thunk — and reading it
    // whole could exhaust the host's memory — so it is read no further and
    // treated as the unparseable File 0 it is.
    let file_zero_error = match tape_map::read_file0_small(store) {
        Ok(SmallRead::Oversized) => {
            return (ContactOutcome::IdentityMismatch { found: None }, facts)
        }
        Ok(SmallRead::Bytes(id_thunk_bytes)) => {
            facts.file0 = Some(id_thunk_bytes.clone());
            let text = String::from_utf8_lossy(&id_thunk_bytes);
            let identity = format::parse_id_thunk_identity(&text);
            facts.identity = identity.as_ref().ok().cloned();
            // `volume-format-v3.md` §7.6: a volume of another layout
            // is known by File 0's label and layout alone, BEFORE anything
            // else of it is read: its seal pointer and seal are of a layout
            // this tapectl does not parse, so they are not asked.
            if let Some(other) = format::recognise_other_layout(&text) {
                return (ContactOutcome::OtherLayout(other), facts);
            }
            let matches = matches!(
                &identity,
                Ok(id) if id.label == expected_label && id.uuid == expected_uuid
            );

            // THE TAPE'S OWN seal pointer, consulted whether or not the
            // identity matched (issue #208, 2026-09-17 pre-production review).
            //
            // This used to sit inside the `!matches` arm below, which left the
            // matching-identity case relying entirely on the CALLER's
            // `seal_position` argument. For `resume_checking` that is sound --
            // its layout is rehydrated from the very session that wrote this
            // tape, so its seal entry is where the seal really is. For
            // `volume_write` it is not: its layout is freshly built from
            // whatever is staged NOW, so its seal position matches the tape's
            // only when the new content happens to lay out identically. Write
            // different content to a tape the catalog still believes is
            // `initialized` -- a DB restored from a backup predating the seal,
            // or a row a rebuild left alone -- and the probe reads a position
            // with no marker, returns `Matches`, and a SEALED tape is
            // overwritten. ADR-0003 forbids that outright and `--force` cannot
            // reach it, so the guard must not depend on the caller guessing the
            // right position.
            //
            // The tape's self-reported `[layout].seal_marker` has no such
            // problem: it is where THIS tape says its own seal is. Probing it
            // first is strictly more conservative -- it can only add refusals,
            // and only for tapes that genuinely carry a parsing seal marker.
            // Re-initialising a cartridge is unaffected: that path erases the
            // medium first, so File 0 is gone or unparseable long before here.
            if let Ok(pointers) = format::parse_id_thunk_layout_pointers(&text) {
                facts.seal_pointer = Some(i64::from(pointers.seal_marker));
                if pointers.seal_marker >= 0 {
                    let position = pointers.seal_marker as u32;
                    // File 0 read, so the tape is not blank at BOT.
                    match facts.probe_seal(store, position, None) {
                        SealProbe::Parses { position } => {
                            return (
                                ContactOutcome::AlreadySealed {
                                    seal_position: position,
                                },
                                facts,
                            );
                        }
                        // Issue #460, before the identity is weighed: a
                        // foreign File 0 whose seal does not read is not a
                        // plain mismatch `--force` may overwrite, and a
                        // matching one is not `Matches`.
                        SealProbe::Unreadable { position, error } => {
                            return (ContactOutcome::SealUnreadable { position, error }, facts);
                        }
                        SealProbe::Absent => {}
                    }
                }
            }

            if !matches {
                // The sealed case already returned above (issue #208), so a
                // mismatch reaching here is a genuinely unsealed foreign or
                // stale tape. That is what `--force` is allowed to overwrite;
                // issue #27's headline scenario -- a foreign-but-SEALED
                // cartridge presenting as a plain mismatch the flag could
                // defeat -- is closed by the hoisted probe, not here.
                //
                // Issue #327: `Store::read_file` succeeds with zero bytes when
                // File 0 is only a filemark (`TapeStore`: the first read
                // returns 0), and "" fails to parse just as garbage does. The
                // two are different facts and are reported as such; both
                // still refuse.
                if id_thunk_bytes.is_empty() {
                    return (ContactOutcome::EmptyFileZero, facts);
                }
                return (
                    ContactOutcome::IdentityMismatch {
                        found: identity.ok(),
                    },
                    facts,
                );
            }
            None
        }
        Err(e) => Some(e.to_string()),
    };

    // Issue #400: an unreadable File 0 is blank only on positive evidence,
    // asked of the medium itself. Asked before the seal probe below, which
    // stays independent of it: a File-0-unreadable-but-sealed-tail tape is
    // exactly the front/tail damage asymmetry `volume-format-v3.md` §5
    // designs for.
    let blank = file_zero_error
        .as_ref()
        .and_then(|_| tape_map::BlankAtBot::prove(store));

    // The caller's position — not read again when it is the tape's own
    // pointer, probed just above (issue #403).
    if let Some(seal_pos) = seal_position {
        match facts.probe_seal(store, seal_pos, blank.as_ref()) {
            SealProbe::Parses { position } => {
                return (
                    ContactOutcome::AlreadySealed {
                        seal_position: position,
                    },
                    facts,
                );
            }
            SealProbe::Unreadable { position, error } => {
                return (ContactOutcome::SealUnreadable { position, error }, facts);
            }
            SealProbe::Absent => {}
        }
    }

    let outcome = match file_zero_error {
        None => ContactOutcome::Matches,
        Some(_) if blank.is_some() => ContactOutcome::Blank,
        Some(error) => ContactOutcome::FileZeroUnreadable { error },
    };
    (outcome, facts)
}

/// Whether a resume that met [`ContactOutcome::AlreadySealed`] may skip the
/// write phase and re-enter `confirm` directly, instead of quarantining —
/// ADR-0012's 2026-09-21 amendment, "`volume resume` re-confirms a tape that
/// is already sealed" (issues #260/#267).
///
/// All three of the ruling's conditions are re-derived HERE from what the
/// contact READ ([`ContactFacts`]), never from which internal branch of
/// [`contact_report`] produced the `AlreadySealed` outcome — that function
/// reports the exact same shape for a genuinely FOREIGN sealed tape (its seal
/// probe runs "whether or not the identity matched", issue #208) and, even
/// when the identity DOES match, can report a position it verified only via
/// the CALLER's own guess rather than the tape's self-reported pointer:
///
/// 1. File 0's identity (label + uuid) matches `expected_label`/
///    `expected_uuid`.
/// 2. File 0's OWN recorded `[layout] seal_marker` pointer equals
///    `expected_seal_position` (this session's own Layout).
/// 3. The bytes read at that exact position parse as a seal marker.
///
/// Until issue #403 this re-read File 0 and the seal itself — a rewind and a
/// second long locate to the end of the tape, on top of the contact's own —
/// to keep the decision independent of the contact's verdict. The facts
/// keep it just as independent: they are the raw reads, File 0's own
/// pointer is condition 2's only source, and the seal bytes are the ones
/// read at that position in this same contact.
///
/// Any failure — File 0 unreadable, unparseable, a non-matching identity, no
/// recorded pointer, a pointer that disagrees with this session's Layout, or
/// a position that does not parse as a seal marker — returns
/// [`Reconfirm::Quarantine`], and the caller keeps today's behaviour:
/// quarantine, never proceed.
///
/// From 1.6.0 condition 3 is "the seal rule 6 locates for that position"
/// (#420): the planned position M, or K+1 on a tape that ended early. The
/// answer is the ending the seal states, which the confirm then checks: a
/// seal at M is the full ending; one before it must be the short seal at
/// K+1 (`ended_after = K`, classified short against the plan's count),
/// else this is not this session's seal.
///
/// A seal this tapectl must not interpret (a feature it does not know,
/// `volume-format-v3.md` §1.2 rule 1), found where conditions 1 and 2 hold,
/// gets one handling wherever it sits, at M or before it (#649 P5, ADR-0012
/// item 345): [`Reconfirm::Refuse`], with the seal's own refusal, the
/// sentence every reader gives. It is not re-confirmed (the chain walk could
/// only end inconclusive) and not quarantined.
fn resume_reconfirm_eligible(
    facts: &ContactFacts,
    expected_label: &str,
    expected_uuid: &str,
    expected_seal_position: Option<u32>,
) -> Reconfirm {
    let Some(expected_seal_position) = expected_seal_position else {
        return Reconfirm::Quarantine;
    };
    let Some(identity) = facts.identity.as_ref() else {
        return Reconfirm::Quarantine;
    };
    if identity.label != expected_label || identity.uuid != expected_uuid {
        return Reconfirm::Quarantine;
    }
    if facts.seal_pointer != Some(i64::from(expected_seal_position)) {
        return Reconfirm::Quarantine;
    }
    let Some((position, seal)) = facts.accepted_seal(expected_seal_position) else {
        return Reconfirm::Quarantine;
    };
    if let Some(why) = seal.refusal() {
        return Reconfirm::Refuse(why);
    }
    if position == expected_seal_position {
        return Reconfirm::Confirm(Ending::Full);
    }
    match seal.ending(u64::from(expected_seal_position) + 1) {
        format::SealEnding::Short { ended_after } if u64::from(position) == ended_after + 1 => {
            match u32::try_from(ended_after) {
                Ok(ended_after) => Reconfirm::Confirm(Ending::Short { ended_after }),
                Err(_) => Reconfirm::Quarantine,
            }
        }
        _ => Reconfirm::Quarantine,
    }
}

/// What [`resume_reconfirm_eligible`] decided of a resume that met
/// [`ContactOutcome::AlreadySealed`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reconfirm {
    /// This session's own seal: re-enter confirm with the ending it states.
    Confirm(Ending),
    /// This session's own tape, sealed by a seal this tapectl must not
    /// interpret: refuse, naming the seal's requirement (#649 P5).
    Refuse(String),
    /// Not this session's seal: quarantine, as before.
    Quarantine,
}

/// Whether THIS volume's own `seal()` already ran — `volumes.sealed_at`
/// (migration 018), ADR-0012's 2026-09-21 correction "the seal is RECORDED,
/// not inferred" (issue #277).
///
/// `sealed_at` is set at the single production `seal()` call site
/// (`write::finish_session`, immediately after `ready.seal(store)` returns
/// `Ok`) -- and, for a process that died in the window after that, by the
/// resume that finds its tape sealed ([`record_seal_found_at_resume`], issue
/// #460) -- write-once either way, and is never cleared afterward by any
/// confirm outcome —
/// not even an `Inconclusive` confirm's `mark_writes(..., "interrupted")`
/// (`SealedPending::confirm`). That is what makes its mere presence settle
/// what `ContactFacts::probe_seal` cannot: whether an unreadable seal position
/// means "never sealed" (this volume's `sealed_at` is still NULL — the seal
/// is genuinely still owed) or "sealed, but this read attempt failed" (this
/// volume's `sealed_at` is set — the seal must never be attempted again).
/// [`InterruptedSession::resume_checking`] consults this before it will
/// ever reposition the store or call `seal()` again.
fn seal_recorded(conn: &Connection, volume_id: i64) -> Result<bool> {
    let sealed_at: Option<String> = conn.query_row(
        "SELECT sealed_at FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    Ok(sealed_at.is_some())
}

/// Record that this volume's seal exists, from a resume that found it on the
/// tape and is about to re-enter `confirm` (issue #460): `sealed_at`, write-
/// once like `finish_session`'s own write of it (`COALESCE`), from the seal
/// marker's own time in the catalog's form, else now.
///
/// `finish_session` records it the moment `seal()` returns; a process that
/// died after the marker was on the tape and before that write left it NULL,
/// and a first resume re-confirms without ever setting it. Only the
/// `AlreadySealed` arm that passed [`resume_reconfirm_eligible`] calls this --
/// a tape that merely looks sealed (a foreign one, a position that disagrees)
/// is quarantined and must not stamp this volume's row.
///
/// From 1.6.0 (#420) a short seal's `ended_after` is recorded with it, in the
/// same statement (`layout-session.md`: "written in the same transaction as
/// `sealed_at` … on a resume … from the seal it located"); a full one leaves
/// `volumes.ended_after` as it is (NULL).
fn record_seal_found_at_resume(
    conn: &Connection,
    volume_id: i64,
    seal_bytes: Option<&[u8]>,
    ending: Ending,
) -> Result<()> {
    let sealed_at = seal_bytes
        .and_then(|b| format::parse_seal_marker(&String::from_utf8_lossy(b)).ok())
        .and_then(|seal| format::catalog_timestamp(&seal.sealed_at));
    let ended_after = ending.recorded_ended_after();
    busy::retry(BusyPolicy::DEFAULT, "the seal", || {
        Ok(conn.execute(
            "UPDATE volumes SET sealed_at = COALESCE(sealed_at, COALESCE(?2, datetime('now'))),
                    ended_after = COALESCE(?3, ended_after)
             WHERE id = ?1",
            params![volume_id, sealed_at, ended_after],
        )?)
    })?;
    Ok(())
}

// ── a full readback continues an interrupted one (#410) ──

/// An interrupted full readback a new one continues (issue #410): which
/// readback session it was, and what it had read back clean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Continuation {
    /// The `verification_sessions` row being continued.
    pub session_id: i64,
    pub checkpoints: Checkpoints,
}

impl Continuation {
    /// The checkpoints, for [`ConfirmPlan::resuming`].
    pub fn checkpoints(this: Option<&Self>) -> Option<&Checkpoints> {
        this.map(|c| &c.checkpoints)
    }
}

/// What the previous readback of this volume read back clean, when it is
/// one a full readback may continue (issue #410): the volume's latest
/// `verification_sessions` row is a FULL one that never finished —
/// `in_progress` (its process died) or `aborted` (a stopped verify, or the
/// startup sweep's word for a dead one) — with checkpoints all taken
/// against one front index. A readback that finished, passed or failed, is
/// never continued: a failed one is re-read whole, so a drive that was
/// cleaned in between gets to read everything again.
///
/// Nor is one any of whose files was read back at or before the volume's
/// recorded write abort: ADR-0012's 2026-09-23 adoption rule wants a full
/// readback wholly after the abort ([`aborted_adoption`], by `started_at`),
/// and a continuation would otherwise let files read before it stand in a
/// verify that started after it. A skipped file keeps the time it was
/// actually read ([`record_checkpoint`]), so this holds down a chain of
/// interruptions too.
///
/// Nor is one any of whose files was read back at or before the end of a
/// `cartridge erase` that began to write this volume's cartridge
/// ([`last_erase_begun`]; RV3-2, #633): the tape may have been blanked since.
/// `volume unretire` counts only a full verify started after such an erase
/// (`destructive::volume::refuse_an_unrecorded_erase`), and a continuation,
/// dated from its oldest read, would pass and still be refused.
///
/// Nor is one whose oldest read is older than the volume's resolved
/// `verify_interval_days` ([`crate::policy::volume_verify_interval_days`];
/// ADR-0012 2026-10-07 item 1): the readback that concludes is dated from
/// that read ([`STARTED_AT_FROM_CHECKPOINTS`]), and must not be one the
/// policy already calls overdue. With no interval on the volume, there is
/// no age limit. `default_verify_interval_days` is `[defaults]
/// verify_interval_days`, the interval of every unit whose archive set names
/// none (issue #453); a caller with no `Config` passes `None` and gets the
/// archive sets' intervals alone.
///
/// Shared by the write's confirm and `volume verify` (both record their
/// readbacks in `verification_sessions`), so either continues the other's
/// interrupted readback: the checkpoints are anchored to File 3's bytes,
/// not to the command that took them.
pub(crate) fn interrupted_readback(
    conn: &Connection,
    volume_id: i64,
    default_verify_interval_days: Option<i64>,
) -> Result<Option<Continuation>> {
    let latest: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT id, verify_type, outcome FROM verification_sessions
             WHERE volume_id = ?1 ORDER BY id DESC LIMIT 1",
            params![volume_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((session_id, verify_type, outcome)) = latest else {
        return Ok(None);
    };
    if verify_type != Tier::Integrity.verify_type()
        || !matches!(outcome.as_str(), "in_progress" | "aborted")
    {
        return Ok(None);
    }
    let rows: Vec<(u32, String, String, String)> = conn
        .prepare(
            "SELECT position, sha256, front_index_sha256, checked_at FROM readback_checkpoints
             WHERE session_id = ?1",
        )?
        .query_map(params![session_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some(front_index_sha256) = rows.first().map(|(_, _, fi, _)| fi.clone()) else {
        return Ok(None);
    };
    if rows.iter().any(|(_, _, fi, _)| *fi != front_index_sha256) {
        return Ok(None);
    }
    if let Some(aborted_at) = recorded_abort_time(conn, volume_id)? {
        if rows.iter().any(|(_, _, _, at)| *at <= aborted_at) {
            return Ok(None);
        }
    }
    if let Some(erased_at) = last_erase_begun(conn, volume_id)? {
        if rows.iter().any(|(_, _, _, at)| *at <= erased_at) {
            tracing::info!(
                erase = erased_at,
                "not continuing the interrupted full readback: a cartridge erase began after \
                 some of its reads, so every file is read again"
            );
            return Ok(None);
        }
    }
    // ADR-0012 2026-10-07 item 1: a continuation carries its oldest read
    // into the readback that concludes (its `started_at`,
    // [`STARTED_AT_FROM_CHECKPOINTS`]), so one whose oldest read is already
    // older than the volume's verify interval would conclude a verify the
    // policy calls overdue. It is not continued: everything is read again.
    // "Older than" is exact (`now - N days`), not `audit`'s whole days.
    let oldest = rows
        .iter()
        .map(|(_, _, _, at)| at.as_str())
        .min()
        .expect("rows is not empty: front_index_sha256 came from its first");
    //
    // The gate is total over any stored interval (`archive-set` refuses a
    // new one below 1 since #422, but a row written before keeps its
    // value, and the column has no CHECK): 0 or below makes every read
    // already too old, as `audit` reads it (always overdue); one reaching
    // past any date is no limit; and a `checked_at` that does not parse is
    // read again — never an error, which would block every full confirm and
    // verify of the volume until the set was edited.
    if let Some(days) =
        crate::policy::volume_verify_interval_days(conn, volume_id, default_verify_interval_days)?
    {
        let cutoff = chrono::Duration::try_days(days.max(0))
            .and_then(|d| chrono::Utc::now().naive_utc().checked_sub_signed(d));
        let too_old = match (
            cutoff,
            chrono::NaiveDateTime::parse_from_str(oldest, "%Y-%m-%d %H:%M:%S"),
        ) {
            (None, _) => false,
            (Some(cutoff), Ok(oldest)) => oldest < cutoff,
            (Some(_), Err(e)) => {
                tracing::warn!(
                    oldest_read = oldest,
                    error = %e,
                    "a readback checkpoint's checked_at does not parse; every file is read again"
                );
                true
            }
        };
        if too_old {
            tracing::info!(
                oldest_read = oldest,
                verify_interval_days = days,
                "not continuing the interrupted full readback: its oldest read is older than \
                 the volume's verify interval, so every file is read again"
            );
            return Ok(None);
        }
    }
    Ok(Some(Continuation {
        session_id,
        checkpoints: Checkpoints {
            front_index_sha256,
            passed: rows.into_iter().map(|(p, sha, _, _)| (p, sha)).collect(),
        },
    }))
}

/// Record one file a full readback read back clean, under readback session
/// `session_id` (issue #410), as the walk goes. A file the readback skipped
/// on `continuing`'s word keeps the time it was actually read there, not
/// now: what a checkpoint dates is the read. Best-effort: a row that cannot
/// be written costs one re-read on a later continuation, never the readback
/// itself, so a failure is warned about and swallowed.
pub(crate) fn record_checkpoint(
    conn: &Connection,
    session_id: i64,
    continuing: Option<&Continuation>,
    c: Checkpoint<'_>,
) {
    if let Err(e) = conn.execute(
        "INSERT OR IGNORE INTO readback_checkpoints
             (session_id, position, sha256, front_index_sha256, checked_at)
         VALUES (?1, ?2, ?3, ?4, COALESCE(
             (SELECT checked_at FROM readback_checkpoints
              WHERE session_id = ?5 AND position = ?2 AND sha256 = ?3
                AND front_index_sha256 = ?4),
             datetime('now')))",
        params![
            session_id,
            c.position,
            c.sha256,
            c.front_index_sha256,
            continuing.map(|k| k.session_id),
        ],
    ) {
        tracing::warn!(
            position = c.position,
            error = %e,
            "could not record a readback checkpoint (an interruption would re-read this file)"
        );
    }
}

/// The `SET` clause that dates a concluding full readback from its oldest
/// read (ADR-0012 2026-10-07 item 1): `started_at` becomes the oldest
/// `checked_at` among the readback's checkpoints when one predates it — a
/// file it skipped on a continued readback's word keeps the time it was
/// actually read ([`record_checkpoint`]), so this is the oldest skipped
/// file's read; a file read now is never older than the session's start.
/// A readback that continued nothing keeps its own start, as does a quick
/// one (it keeps no checkpoints). So freshness never overstates what was
/// read when. Stays strictly after a recorded write abort, because
/// [`interrupted_readback`] continues nothing read at or before one.
///
/// One clause for both writers of a concluding readback — the write's
/// confirm and `volume verify` — appended to their completing `UPDATE
/// verification_sessions ... SET`.
pub(crate) const STARTED_AT_FROM_CHECKPOINTS: &str = "started_at = MIN(started_at, COALESCE(
         (SELECT MIN(c.checked_at) FROM readback_checkpoints c
           WHERE c.session_id = verification_sessions.id),
         started_at))";

// ── `volume resume` adopts an aborted, sealed, cleared session (#280) ──

/// Whether `volume resume` may adopt a volume's `aborted` write session —
/// ADR-0012's 2026-09-23 amendment (issue #280, Option 2). The ONE
/// derivation of that answer: [`InterruptedSession::adopt_aborted`] gates on
/// it, `write::volume_resume` names its refusals from it, and `volume
/// verify`'s clean-clear message decides whether to name `volume resume`
/// from it (via [`resume_would_reconfirm`]) — never a second copy (#96).
///
/// The variants other than `Adoptable` are the amendment's conditions, in
/// its order, and the first unmet one is the one reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbortedAdoption {
    /// Every condition holds: resume re-enters `confirm` on this session.
    Adoptable,
    /// `volumes.status` is not `initialized` — not a write target at all,
    /// so resume refuses on status long before this question (ADR-0012).
    NotInitialized { status: String },
    /// Condition 1: `volumes.sealed_at` is NULL. The session was aborted
    /// before its own `seal()` returned, so there is no sealed tape to
    /// re-confirm — and the seal is RECORDED, never inferred (the
    /// 2026-09-21 amendment). Not resumable, ever.
    NotSealed,
    /// Condition 2, first half: `observed_condition` is not `'ok'`.
    /// Resolved by a clean full verify (`tapectl volume verify <label>`).
    ConditionNotOk { condition: String },
    /// Condition 2's timestamp has nothing to be later than: no `events`
    /// row records this volume's session being aborted
    /// (`write_aborted`/`write_quarantined`). Refused rather than inferred.
    NoRecordedAbort,
    /// Condition 2, second half: no `verification_sessions` row with
    /// `verify_type = 'full'` and `outcome = 'passed'` STARTED strictly after
    /// the recorded abort. `observed_condition = 'ok'` alone is not evidence
    /// — a `volume abort`ed session's condition may never have been
    /// quarantined at all.
    NoCleanFullVerifyAfterAbort { aborted_at: String },
}

/// What `volume resume` finds in a volume's `writes` rows, before it
/// touches the tape. The row-level half of resume's admission, shared by
/// `write::volume_resume` and [`resume_would_reconfirm`] so the two cannot
/// disagree about which session resume would pick up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeAdmission {
    /// At least one `interrupted` row: [`InterruptedSession::rehydrate`]
    /// adopts it, exactly as before #280.
    Interrupted,
    /// No `interrupted`, `planned` or `in_progress` row, at least one
    /// `aborted` row, and [`AbortedAdoption`]'s verdict on it.
    Aborted(AbortedAdoption),
    /// Anything else (`planned`/`in_progress` rows, only `completed`/`failed`
    /// rows, or none): nothing resume adopts; `write::nothing_to_resume`
    /// names why.
    Nothing,
}

/// The recorded time this volume's write session was aborted: the latest
/// `events` row for the volume whose action is one of the two every
/// abort-to-`aborted` path logs — `write_aborted` (`write::volume_abort`, in
/// the same transaction as the status flip; `write::finish_session`'s
/// execute-abort arm) or `write_quarantined` ([`record_quarantine`], in the
/// same transaction as the status flip, for confirm's Quarantined arm and
/// resume's own divergence arms — issue #324). `None` when
/// no such row exists; the caller refuses rather than guessing.
fn recorded_abort_time(conn: &Connection, volume_id: i64) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT MAX(timestamp) FROM events
         WHERE entity_type = 'volume' AND entity_id = ?1
           AND action IN ('write_aborted', 'write_quarantined')",
        params![volume_id],
        |r| r.get(0),
    )?)
}

/// When the latest `cartridge erase` that began to write this volume's
/// cartridge ended (or began, for one that never closed), from the contacts
/// recorded on the cartridge the volume is mounted on or on the volume itself
/// (a chip that gave no serial). `None` when there was none.
fn last_erase_begun(conn: &Connection, volume_id: i64) -> Result<Option<String>> {
    Ok(conn.query_row(
        &format!(
            "SELECT MAX(COALESCE(cc.closed_at, cc.opened_at)) FROM cartridge_contacts cc
             WHERE (cc.volume_id = ?1
                    OR cc.cartridge_id IN (SELECT cartridge_id FROM cartridge_volumes
                                            WHERE volume_id = ?1 AND unmounted_at IS NULL))
               AND {}",
            crate::destructive::volume::erase_began_sql("cc")
        ),
        params![volume_id],
        |r| r.get(0),
    )?)
}

/// ADR-0012's 2026-09-23 amendment, conditions 1 and 2, evaluated from
/// recorded rows only — see [`AbortedAdoption`]. Condition 3 (File 0
/// identity and the seal position agreeing with this session's layout) is
/// the tape's to answer, and `InterruptedSession::resume_checking` keeps
/// answering it exactly as it does for an `interrupted` session.
///
/// This does not look at `writes` rows; [`resume_admission`] decides
/// whether there is an aborted session to ask about at all.
pub fn aborted_adoption(conn: &Connection, volume_id: i64) -> Result<AbortedAdoption> {
    let (status, sealed_at, condition): (String, Option<String>, String) = conn.query_row(
        "SELECT status, sealed_at, observed_condition FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if status != "initialized" {
        return Ok(AbortedAdoption::NotInitialized { status });
    }
    if sealed_at.is_none() {
        return Ok(AbortedAdoption::NotSealed);
    }
    if condition != "ok" {
        return Ok(AbortedAdoption::ConditionNotOk { condition });
    }
    let Some(aborted_at) = recorded_abort_time(conn, volume_id)? else {
        return Ok(AbortedAdoption::NoRecordedAbort);
    };
    // Strictly later, and by `started_at`: the whole readback must postdate
    // the abort. `datetime('now')` has one-second resolution, so a verify
    // recorded in the same second as the abort is refused — the safe side.
    let cleared_after: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM verification_sessions
                       WHERE volume_id = ?1 AND verify_type = 'full'
                         AND outcome = 'passed' AND started_at > ?2)",
        params![volume_id, aborted_at],
        |r| r.get(0),
    )?;
    if !cleared_after {
        return Ok(AbortedAdoption::NoCleanFullVerifyAfterAbort { aborted_at });
    }
    Ok(AbortedAdoption::Adoptable)
}

/// The row-level admission — see [`ResumeAdmission`].
pub fn resume_admission(conn: &Connection, volume_id: i64) -> Result<ResumeAdmission> {
    let statuses: Vec<String> = conn
        .prepare("SELECT DISTINCT status FROM writes WHERE volume_id = ?1")?
        .query_map(params![volume_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let has = |s: &str| statuses.iter().any(|x| x == s);
    if has("interrupted") {
        return Ok(ResumeAdmission::Interrupted);
    }
    if has("planned") || has("in_progress") || !has("aborted") {
        return Ok(ResumeAdmission::Nothing);
    }
    Ok(ResumeAdmission::Aborted(aborted_adoption(conn, volume_id)?))
}

/// Whether `tapectl volume resume <label>` would, right now, pick this
/// volume's session up and re-enter `confirm` on its recorded seal — the
/// question `volume verify`'s clean-clear message asks before it names
/// `volume resume` (issue #280). Built only from the gates resume itself
/// applies before touching the tape, through the same functions:
/// `coverage::is_write_target` and `coverage::has_completed_write`, then
/// [`resume_admission`] — `Aborted(Adoptable)`, or `Interrupted` with the
/// seal recorded (the 2026-09-21 amendment's re-confirm).
pub fn resume_would_reconfirm(conn: &Connection, volume_id: i64) -> Result<bool> {
    let (status, condition): (String, String) = conn.query_row(
        "SELECT status, observed_condition FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !crate::policy::coverage::is_write_target(&status, &condition)
        || crate::policy::coverage::has_completed_write(conn, volume_id)?
    {
        return Ok(false);
    }
    Ok(match resume_admission(conn, volume_id)? {
        ResumeAdmission::Aborted(AbortedAdoption::Adoptable) => true,
        ResumeAdmission::Interrupted => seal_recorded(conn, volume_id)?,
        ResumeAdmission::Aborted(_) | ResumeAdmission::Nothing => false,
    })
}

/// Whether this volume's `aborted` write session is one `tapectl volume
/// resume <label>` would re-confirm once a clean full verify of the volume
/// is recorded — the question `stage create`'s refusal for an abandoned
/// stage set asks before it tells the operator that releasing the staged
/// files forfeits a re-confirmation (issue #325). Unlike
/// [`resume_would_reconfirm`] it does not require that verify to have
/// happened yet: the operator is told to run it. Built from the same gates
/// `write::volume_resume` applies, through the same functions — the volume
/// is `initialized` with no completed write, and [`resume_admission`] finds
/// an aborted session whose only unmet conditions (if any) are the ones a
/// clean full verify resolves (`ConditionNotOk`,
/// `NoCleanFullVerifyAfterAbort`). `NotSealed`, `NotInitialized` and
/// `NoRecordedAbort` never become adoptable, so they answer `false`.
pub fn aborted_session_reconfirmable_after_verify(
    conn: &Connection,
    volume_id: i64,
) -> Result<bool> {
    let status: String = conn.query_row(
        "SELECT status FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    if status != "initialized" || crate::policy::coverage::has_completed_write(conn, volume_id)? {
        return Ok(false);
    }
    Ok(matches!(
        resume_admission(conn, volume_id)?,
        ResumeAdmission::Aborted(
            AbortedAdoption::Adoptable
                | AbortedAdoption::ConditionNotOk { .. }
                | AbortedAdoption::NoCleanFullVerifyAfterAbort { .. }
        )
    ))
}

/// Whether the frozen layout of this volume's `aborted` session is still on
/// disk: its session directory's `layout.json`, which `volume resume` reads
/// to re-confirm the session. A forced `stage clean` reclaims that directory,
/// and no verify brings it back, so every text that would name "verify, then
/// resume" asks this first (issue #330; review 16 WP-8). A session with no
/// recorded directory has none.
pub(crate) fn aborted_session_layout_on_disk(conn: &Connection, volume_id: i64) -> Result<bool> {
    Ok(aborted_session_layout_file(conn, volume_id)?.is_some_and(|file| file.is_file()))
}

/// Where the frozen layout of this volume's `aborted` session is, or was:
/// `layout.json` in its recorded session directory, so a text that finds it
/// gone names the path it looked at. `None` when no directory is recorded.
pub(crate) fn aborted_session_layout_file(
    conn: &Connection,
    volume_id: i64,
) -> Result<Option<std::path::PathBuf>> {
    let dir: Option<String> = conn
        .query_row(
            "SELECT session_dir FROM writes WHERE volume_id = ?1 AND status = 'aborted' \
             AND session_dir IS NOT NULL ORDER BY id LIMIT 1",
            params![volume_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(dir.map(|d| std::path::Path::new(&d).join(crate::volume::build::LAYOUT_SIDECAR)))
}

impl PlannedSession {
    /// `PlannedSession -> ExecuteOutcome`, checking for interruption via the
    /// real process-global signal flag. See [`Self::execute_checking`] for
    /// the injectable form tests use.
    pub fn execute(self, conn: &Connection, store: &mut dyn Store) -> Result<ExecuteOutcome> {
        self.execute_checking(conn, store, crate::signal::is_interrupted)
    }

    /// `PlannedSession -> ExecuteOutcome` with an injectable interruption
    /// predicate. `is_interrupted` is checked BETWEEN entries only — a
    /// mid-file kill is a crash, handled by the startup sweep
    /// (`crate::db::recover_orphaned_sessions`), not by this loop. Split out
    /// from [`Self::execute`] so tests can control exactly when "SIGINT
    /// fires" without touching the real process-global flag
    /// (`crate::signal::is_interrupted`), which is process-wide state that
    /// Rust's multithreaded test runner would otherwise leak across tests.
    pub fn execute_checking(
        self,
        conn: &Connection,
        store: &mut dyn Store,
        mut is_interrupted: impl FnMut() -> bool,
    ) -> Result<ExecuteOutcome> {
        // Issue #461: ALL of this session's `writes` rows go `in_progress`, or
        // none do. A `conn.execute` per row left a split session when the
        // catalog went busy part-way: the flipped rows were swept to
        // `interrupted` and adopted by a resume that then had no row for a
        // slice (the `.expect("plan() populated slice_write_id…")` in
        // `run_entries`), the rest stayed `planned` and invisible to it. One
        // IMMEDIATE transaction, retried whole on a busy catalog (issue
        // #377 rule 3): a dropped transaction rolls back, so each attempt
        // starts clean, and a catalog still busy past the budget fails here,
        // with every row `planned` and the tape untouched.
        busy::retry(BusyPolicy::DEFAULT, "the write session's start", || {
            let tx = busy::immediate_tx(conn)?;
            for (write_id, _) in &self.write_ids {
                tx.execute(
                    "UPDATE writes SET status = 'in_progress',
                     started_at = COALESCE(started_at, datetime('now'))
                     WHERE id = ?1",
                    params![write_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })?;
        run_entries(
            conn,
            store,
            self.built,
            self.volume_id,
            self.write_ids,
            self.slice_write_id,
            0,
            &mut is_interrupted,
            park_marker_from_env(),
            self.post_warning_bytes,
        )
    }
}

impl InterruptedSession {
    /// Why execution stopped, when it was not an interrupt (issue #408): a
    /// staged file that could not be read, or a drive error other than a
    /// full medium. `None` for SIGINT.
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// The drive's `post_warning_bytes`, for the `write_early_warning`
    /// event of a warning this resume meets: [`PlannedSession::
    /// with_post_warning_bytes`].
    pub fn with_post_warning_bytes(self, post_warning_bytes: Option<u64>) -> Self {
        Self {
            post_warning_bytes,
            ..self
        }
    }

    /// The Layout this session will resume against. Exposed because the CLI
    /// orchestrator (`write::volume_resume`) needs it BEFORE `resume`
    /// consumes `self`: the tenant-envelope entries are where a restarted
    /// process learns which tenants' keys to require (there is no staged
    /// batch to derive them from), and the post-confirm bookkeeping needs the
    /// slice entries.
    pub fn layout(&self) -> &super::layout_model::Layout {
        &self.built.layout
    }

    /// What the write that began this session asked for once its tape is
    /// sealed, read from the session directory ([`WriteIntent::read`]):
    /// `None` for a session directory written before tapectl 1.9.0. Read only
    /// by `volume resume`, never by [`Self::rehydrate`], so a record that does
    /// not read refuses the resume and nothing else.
    pub fn recorded_intent(&self) -> Result<Option<WriteIntent>> {
        WriteIntent::read(&self.built.session_dir)
    }

    /// Whether resuming this session can only READ the tape: its volume's
    /// seal is recorded (`volumes.sealed_at`, [`seal_recorded`]), so
    /// [`Self::resume_checking`] ends in `Confirming` or `Quarantined` on
    /// every arm and never reaches the write phase — the `Blank | Matches`
    /// arm returns `Confirming` on a recorded seal, the other two arms
    /// return before writing, and an adopted `aborted` session is refused
    /// outright past them. `volume resume` opens the drive read-only on this
    /// answer (issue #407), so a sealed tape shelved write-protected can be
    /// re-confirmed without sliding the tab. A write the answer missed would
    /// fail on the read-only descriptor rather than reach the tape.
    pub fn confirm_only(&self, conn: &Connection) -> Result<bool> {
        seal_recorded(conn, self.volume_id)
    }

    /// Send each slice from where the catalog records it now, when that is
    /// not the path this session froze (ADR-0012 item 350 Q44). `volume
    /// read-slices --from <sealed copy>` restores a slice's very ciphertext
    /// to a path of its own, which only the catalog records
    /// (`stage_slices.staging_path`); the session froze the path the slice
    /// had when it was planned. A slice entry is pointed at the catalog's
    /// path when that differs and a file is there; otherwise it keeps the
    /// frozen one, which the revalidation judges as before.
    ///
    /// What the session recorded still guards the file: one of another size
    /// than the session's entry is refused here, before contact; one of the
    /// right size is checked by the L2 hash against the hash the session
    /// recorded as it streams, as every slice is, and by the full hash under
    /// `--prewrite-hash`. The frozen Layout (`layout.json`) is not rewritten,
    /// so a second resume asks the catalog again. No tape byte changes: the
    /// front index records the slice's hash, not its staged path.
    ///
    /// Asked by `volume resume` only on a session that may write (not
    /// [`Self::confirm_only`]), before [`Self::marked_slice_refusal`], which
    /// then judges the marks at the paths the resume will send.
    pub(crate) fn follow_read_back(&mut self, conn: &Connection) -> Result<()> {
        let recorded: HashMap<i64, Option<String>> = conn
            .prepare(
                "SELECT wp.stage_slice_id, sl.staging_path
                 FROM writes w
                 JOIN write_positions wp ON wp.write_id = w.id
                 JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                 WHERE w.volume_id = ?1",
            )?
            .query_map(params![self.volume_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let label = self.built.layout.label.clone();
        let mut wrong_size = Vec::new();
        // Their slice rows: the read-back the refusal names.
        let mut wrong_rows = Vec::new();
        let scope = self.resume_send_scope(conn)?;
        for (index, entry) in self
            .built
            .layout
            .entries
            .iter_mut()
            .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
            .enumerate()
        {
            let (ZoneKind::Slice { stage_slice_id }, ContentSource::Staged(frozen)) =
                (&entry.kind, &entry.source)
            else {
                continue;
            };
            let Some(Some(now)) = recorded.get(stage_slice_id) else {
                continue;
            };
            let now = std::path::PathBuf::from(now);
            if now == *frozen {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&now) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let sent = scope.sends(index, entry.position);
            // ADR-0012 item 354 (Q63): a size is judged only for a slice the
            // resume sends; the repointing below stays for every slice.
            if sent && entry.size_bytes != Some(meta.len()) {
                let owner = staging::slice_owner(conn, *stage_slice_id)?;
                wrong_size.push(format!(
                    "slice {} of \"{}\" v{}: {} is {} bytes, {} recorded",
                    owner.slice_number,
                    owner.unit_name,
                    owner.version,
                    now.display(),
                    meta.len(),
                    entry
                        .size_bytes
                        .map_or_else(|| "no size".to_string(), |b| b.to_string()),
                ));
                wrong_rows.push(*stage_slice_id);
                continue;
            }
            // Told, not only traced: the operator sees the resume send a
            // file other than the one the session froze (item 350 Q44).
            // Only for a slice the resume still sends (ADR-0012 item 352
            // Q52, item 354 Q63): one before the cursor is on the tape
            // already, one past a recorded warning is never sent.
            if sent {
                crate::progress::say(&format!(
                    "volume resume: tape file {} is sent from {}, where the catalog records \
                     the slice now (read back since the session froze {}); the session's \
                     recorded hash still checks it",
                    entry.position,
                    now.display(),
                    frozen.display(),
                ));
            }
            entry.source = ContentSource::Staged(now);
        }
        if wrong_size.is_empty() {
            return Ok(());
        }
        // The read-back by unit, `--from` the sealed copies that hold these
        // very rows and `--version` (item 350 Q44, as the marked slice
        // refusal names it); a bare `volume read-slices` where a row has no
        // such copy.
        let read_back = read_back_of_rows(conn, &wrong_rows)?
            .unwrap_or_else(|| "tapectl volume read-slices".to_string());
        Err(TapectlError::Other(format!(
            "volume resume: refusing to resume volume \"{label}\": the catalog records these \
             staged slices of its session at a path other than the one the session froze \
             (where `volume read-slices` put them), and the resume sends a slice from there, \
             but they are not the size the session recorded:\n  - {}\n\
             Nothing was written and the drive was not touched; the session stays \
             `interrupted`. Read each back again with `{read_back}`, then run \
             `tapectl volume resume {label}`; or clear the session with `tapectl volume abort \
             {label}`, then run `tapectl volume write {label}`, which writes the volume again \
             from the beginning.",
            wrong_size.join("\n  - ")
        )))
    }

    /// What `volume resume` sends, judged by one predicate for the size
    /// refusal and the announcement of [`Self::follow_read_back`] and for
    /// [`Self::marked_slice_refusal`] (ADR-0012 item 354, Q63): from the
    /// catalog cursor on; with a recorded early warning (K), `resume` seals
    /// through `seal_after_recorded_warning`, which sends nothing beyond K,
    /// and from the first `pending` position at or before K only after a
    /// recorded refusal (#531), so nothing at all without one.
    fn resume_send_scope(&self, conn: &Connection) -> Result<ResumeSendScope> {
        let cursor = self.resume_cursor(conn)?;
        let positions = match self.recorded.warning_at {
            None => Some(None),
            Some(k) => {
                let owed = if self.recorded.refusal_after_warning {
                    first_pending_at_or_before(conn, &self.write_ids, k)?
                } else {
                    None
                };
                owed.map(|p| Some((p, k)))
            }
        };
        Ok(ResumeSendScope { cursor, positions })
    }

    /// The catalog's resume cursor, an index into the Layout's content
    /// entries (the seal marker left out): 0 when no slice is written
    /// (restart from BOT), else `first slice index + written slices`.
    fn resume_cursor(&self, conn: &Connection) -> Result<usize> {
        let written_slices = count_written_slices(conn, &self.write_ids)?;
        let first_slice_index = self
            .built
            .layout
            .entries
            .iter()
            .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .ok_or_else(|| {
                TapectlError::Other("resume: layout has no slice entries".to_string())
            })?;
        Ok(if written_slices == 0 {
            0
        } else {
            first_slice_index + written_slices
        })
    }

    /// `volume resume`'s refusal of a slice this session would still send (from
    /// its resume cursor on, ADR-0012 item 352 Q52) that a
    /// write marked when its bytes did not match their recorded hash, and
    /// that still does not (ADR-0012 item 349 Q38); `None` when there is none.
    /// Asked before contact, so the tape does not move: the resume would stop
    /// at the same place again.
    ///
    /// Judged at the catalog cursor (item 352 Q52), not the medium's file
    /// count: a slice issue #403 demotes after the reposition is caught when it
    /// streams, not here.
    ///
    /// Scoped to this session: its Layout's slices, at the paths it sends
    /// ([`Self::follow_read_back`] first: the catalog's path where `volume
    /// read-slices` put one), each judged by [`staging::marked_mismatch`],
    /// the one reader of the mark.
    ///
    /// The remedy (ADR-0012 item 350 Q44, amending Q38's): when a sealed copy
    /// holds every such slice row ([`staging::read_back_sources`]), `volume
    /// read-slices --from` it, then `volume resume`, which sends each slice
    /// read back from where the catalog records it, against the hash the
    /// session recorded. Otherwise the session cannot be continued (a slice
    /// staged again is new ciphertext, which cannot match the hash its front
    /// index already recorded on tape), so `volume abort`, then the slice
    /// replaced ([`staging::incomplete_set_remedy`]), then a fresh `volume
    /// write`, as [`resend_mismatch`] says after a re-send.
    pub(crate) fn marked_slice_refusal(&self, conn: &Connection) -> Result<Option<TapectlError>> {
        let label = &self.built.layout.label;
        // Each (unit, version) in first-seen order: its owner, its problems
        // and the slice rows they are.
        let mut found: Vec<(staging::SliceOwner, Vec<String>, Vec<i64>)> = Vec::new();
        // ADR-0012 item 352 (Q52), item 354 (Q63): only what the resume still
        // sends ([`Self::resume_send_scope`]).
        let scope = self.resume_send_scope(conn)?;
        if scope.sends_nothing() {
            return Ok(None);
        }
        for (index, entry) in self
            .built
            .layout
            .entries
            .iter()
            .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
            .enumerate()
        {
            if !scope.sends(index, entry.position) {
                continue;
            }
            let (ZoneKind::Slice { stage_slice_id }, ContentSource::Staged(path), Some(sha256)) =
                (&entry.kind, &entry.source, entry.sha256.as_deref())
            else {
                continue;
            };
            let Some(problem) = staging::marked_mismatch(path, sha256) else {
                continue;
            };
            let owner = staging::slice_owner(conn, *stage_slice_id)?;
            let line = format!("slice {}: {problem}", owner.slice_number);
            match found
                .iter_mut()
                .find(|(o, ..)| o.unit_id == owner.unit_id && o.version == owner.version)
            {
                Some((_, lines, ids)) => {
                    lines.push(line);
                    ids.push(*stage_slice_id);
                }
                None => found.push((owner, vec![line], vec![*stage_slice_id])),
            }
        }
        if found.is_empty() {
            return Ok(None);
        }
        let mut read_back = Vec::new();
        for (owner, _, ids) in &found {
            match staging::read_back_sources(conn, ids)? {
                Some(from) => read_back.push(staging::read_back_commands(
                    &owner.unit_name,
                    owner.version,
                    &from,
                )),
                None => break,
            }
        }
        const HEAD: &str = "these staged slices, which the resume still has to send, did not \
             match their recorded hash when a write last streamed them to tape, and still do \
             not, so the resume would stop at the first of them again. Nothing was written and \
             the drive was not touched; the session stays `interrupted`.";
        let report = |remedies: &[String], said: &str| {
            let mut report = String::new();
            for ((owner, lines, _), remedy) in found.iter().zip(remedies) {
                report.push_str(&format!("\n  {} v{}:", owner.unit_name, owner.version));
                for line in lines {
                    report.push_str(&format!("\n    - {line}"));
                }
                report.push_str(&format!("\n    {said}: {remedy}"));
            }
            report
        };
        if read_back.len() == found.len() {
            return Ok(Some(TapectlError::Other(format!(
                "volume resume: refusing to resume volume \"{label}\": {HEAD} A sealed copy \
                 holds each of them: read it back as its `read it back:` line says. `volume \
                 read-slices` restores the same ciphertext to a path of its own, which the \
                 catalog records, and the resume sends the slice from there, checked against \
                 the hash the session recorded:{}\n\
                 Then run `tapectl volume resume {label}`, which continues the session.",
                report(&read_back, "read it back")
            ))));
        }
        let mut remedies = Vec::new();
        for (owner, _, ids) in &found {
            remedies.push(staging::incomplete_set_remedy_knowing(
                conn,
                owner.unit_id,
                &owner.unit_name,
                owner.version,
                &owner.unit_status,
                None,
                ids,
            )?);
        }
        let write = crate::error::write_again_command(conn, label);
        Ok(Some(TapectlError::Other(format!(
            "volume resume: refusing to resume volume \"{label}\": {HEAD} No sealed copy holds \
             every one of them to read back, and a slice staged again is new ciphertext, which \
             cannot match the hash the session already recorded on its tape, so the session \
             cannot be continued. Clear it with `tapectl volume abort {label}`, then replace \
             each slice as its `replace it:` line says:{}\n\
             Then run `{write}`, which writes the volume again from the beginning.",
            report(&remedies, "replace it")
        ))))
    }

    /// Reconstruct an interrupted session for `volume_id` from durable state
    /// alone — the `writes`/`write_positions` rows and the frozen session
    /// staging directory they point at — so `tapectl volume resume` can pick
    /// up a session whose process is gone (issue #25, playbook T8 remainder).
    /// Returns `Ok(None)` when there is nothing to resume.
    ///
    /// **The Layout is REHYDRATED, never regenerated.** `build()` is not
    /// reproducible across a process restart, for two independent reasons:
    /// `BuildInputs::created_at` is `chrono::Utc::now()` at `volume_write`
    /// call time and is persisted nowhere, and `BuildInputs::mam_loads` is
    /// `tape::mam::read_mam`'s `load_count`, which increments on every
    /// cartridge load. Either one drifting changes the ID-thunk bytes, hence
    /// File 0's sha256, hence the front index that records it. Since
    /// [`SealedPending::confirm`] diffs the front index read back off the
    /// medium against the Layout it holds, a regenerated Layout would
    /// quarantine a perfectly good tape — silent process corruption, not a
    /// loud failure. `docs/design/layout-session.md`'s Resume rule says the
    /// frozen generated zones "re-hash byte-identical" (re-hash the frozen
    /// files, not re-generate them), and `ContentSource`'s doc comment
    /// records the same conclusion. So this reads `layout.json`
    /// (`build::LAYOUT_SIDECAR`) and points at the ORIGINAL `session_dir`.
    ///
    /// **Only `interrupted` rows are accepted, never `in_progress`.**
    /// `db::open` calls `recover_orphaned_sessions` unconditionally, which
    /// sweeps every `in_progress` row to `interrupted` before any command
    /// holds a `Connection`. A row still `in_progress` by the time this runs
    /// therefore means a LIVE writer in another process — resuming it would
    /// put two processes on one tape. It is skipped rather than adopted.
    ///
    /// This method only READS. `ValidatedLayout::plan` remains the sole
    /// writer of `writes` rows (`UNIQUE(stage_set_id, volume_id)` would
    /// reject an insert here anyway, and `layout-session.md` is explicit that
    /// resume reuses the existing rows).
    pub fn rehydrate(conn: &Connection, volume_id: i64) -> Result<Option<InterruptedSession>> {
        Self::load(conn, volume_id, "interrupted")
    }

    /// Adopt a volume's `aborted` write session for `volume resume` —
    /// ADR-0012's 2026-09-23 amendment (issue #280, Option 2). Returns
    /// `Ok(None)` unless [`resume_admission`] says `Aborted(Adoptable)`: no
    /// `interrupted`/`planned`/`in_progress` row, the seal recorded
    /// (`volumes.sealed_at`), `observed_condition = 'ok'`, and a passing
    /// FULL verify recorded after the recorded abort ([`aborted_adoption`]).
    ///
    /// The session it returns is rehydrated exactly as [`Self::rehydrate`]
    /// rehydrates an interrupted one (the frozen Layout, never a rebuilt
    /// one), and it is marked so that `resume_checking` can only re-enter
    /// `confirm` or quarantine: never `reposition_for_resume`, never a data
    /// write, never `seal()` (ADR-0003). Only a passing `confirm` then moves
    /// its rows to `completed` and the volume to `sealed`; this method writes
    /// nothing.
    pub fn adopt_aborted(conn: &Connection, volume_id: i64) -> Result<Option<InterruptedSession>> {
        if resume_admission(conn, volume_id)?
            != ResumeAdmission::Aborted(AbortedAdoption::Adoptable)
        {
            return Ok(None);
        }
        let session = Self::load(conn, volume_id, "aborted")?;
        // Defence in depth: `load` must hand back a session flagged as
        // adopted, or `resume_checking`'s write-phase refusal cannot fire.
        debug_assert!(session.as_ref().is_none_or(|s| s.adopted_from_aborted));
        Ok(session)
    }

    /// [`Self::load`]'s refusal when one volume's `writes` rows in `status`
    /// name more than one session directory. The directories are listed
    /// plainly, comma-separated — Rust's `{:?}` of the Vec until issue #357.
    fn session_dirs_disagree(label: &str, status: &str, dirs: &[&str]) -> TapectlError {
        TapectlError::Other(format!(
            "volume \"{label}\": its {status} `writes` rows name {} different session \
             directories ({}) — these are not one write session, and resuming would \
             mix frozen files from different builds. Resolve by hand before retrying.",
            dirs.len(),
            dirs.join(", ")
        ))
    }

    /// [`Self::load`]'s refusal of a split session (#541): the `status` rows
    /// it would adopt own none of the slices the frozen Layout plans at
    /// `unowned`, and the volume's other rows are in another state — the
    /// session's rows did not move together. `None` when every row is in
    /// `status` (not a split; nothing here to refuse). The counts of every
    /// state the volume's rows are in are named, and the way on: `volume
    /// abort` makes the unfinished rows `aborted` too, and the next `volume
    /// write` of the label replaces that attempt (#401).
    fn split_session(
        conn: &Connection,
        volume_id: i64,
        label: &str,
        status: &str,
        unowned: &[u32],
    ) -> Result<Option<TapectlError>> {
        let counts: Vec<(String, i64)> = conn
            .prepare(
                "SELECT status, COUNT(*) FROM writes WHERE volume_id = ?1
                 GROUP BY status ORDER BY status",
            )?
            .query_map(params![volume_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if counts.iter().all(|(s, _)| s == status) {
            return Ok(None);
        }
        let states = counts
            .iter()
            .map(|(s, n)| format!("{n} `{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let files = match unowned {
            [one] => format!("tape file {one}"),
            [first, .., last] => {
                format!("{} tape files from {first} to {last}", unowned.len())
            }
            [] => "no tape file".to_string(),
        };
        let way_on = if status == "interrupted" {
            format!(
                "Abandon the session with `tapectl volume abort {label}`, then write its units \
                 again with `tapectl volume write {label}`, which replaces the abandoned attempt."
            )
        } else {
            "Resolve the rows by hand before retrying.".to_string()
        };
        Ok(Some(TapectlError::Other(format!(
            "volume \"{label}\": its write session is split: its `writes` rows are {states}, \
             where one session's rows always move together (a stop part-way through marking \
             them). The `{status}` rows a resume would adopt own none of the slices the \
             session planned at {files}, so it cannot be continued, and tapectl does not \
             guess which part is right. Nothing was written and the cartridge was not \
             touched. {way_on}"
        ))))
    }

    /// `volume_id`'s label, for [`Self::load`]'s refusals before the frozen
    /// Layout (which carries it) is read: asked only on those paths, so a
    /// session that loads asks nothing more. A catalog that cannot answer
    /// gives the volume's id.
    fn label_for_refusal(conn: &Connection, volume_id: i64) -> String {
        conn.query_row(
            "SELECT label FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| format!("id {volume_id}"))
    }

    /// The shared loader behind [`Self::rehydrate`] and
    /// [`Self::adopt_aborted`]: every `writes` row of `volume_id` in
    /// `status`, their one shared session directory, and the frozen Layout
    /// in it.
    fn load(conn: &Connection, volume_id: i64, status: &str) -> Result<Option<InterruptedSession>> {
        // `plan` inserts one row per unit in order, so ordering by id
        // reproduces its `write_ids` sequence exactly.
        let rows: Vec<(i64, i64, Option<String>)> = conn
            .prepare(
                "SELECT id, snapshot_id, session_dir FROM writes
                 WHERE volume_id = ?1 AND status = ?2
                 ORDER BY id",
            )?
            .query_map(params![volume_id, status], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;

        if rows.is_empty() {
            return Ok(None);
        }

        let write_ids: Vec<(i64, i64)> = rows.iter().map(|(id, snap, _)| (*id, *snap)).collect();

        // Every row of one session shares one session directory (plan writes
        // the same value to all of them). Disagreement means these rows are
        // not one session, which is not something to guess through.
        let mut dirs: Vec<&str> = rows
            .iter()
            .map(|(id, _, dir)| {
                dir.as_deref().ok_or_else(|| {
                    let label = Self::label_for_refusal(conn, volume_id);
                    TapectlError::Other(format!(
                        "volume \"{label}\": {status} write {id} has no recorded session \
                         directory. The frozen staging files are the rewrite source; without \
                         them {}",
                        without_frozen_files(&label, status)
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        dirs.sort_unstable();
        dirs.dedup();
        if dirs.len() > 1 {
            return Err(Self::session_dirs_disagree(
                &Self::label_for_refusal(conn, volume_id),
                status,
                &dirs,
            ));
        }
        let session_dir = Path::new(dirs[0]).to_path_buf();

        let sidecar = session_dir.join(super::build::LAYOUT_SIDECAR);
        let json = std::fs::read(&sidecar).map_err(|e| {
            let label = Self::label_for_refusal(conn, volume_id);
            TapectlError::Other(format!(
                "volume \"{label}\": cannot read the frozen layout at {}: {e}. The frozen \
                 staging files are the rewrite source, and the Layout cannot be rebuilt (its \
                 ID thunk embeds a `created_at` and a MAM load count that no longer exist); \
                 without them {}",
                sidecar.display(),
                without_frozen_files(&label, status)
            ))
        })?;
        let layout: super::layout_model::Layout = serde_json::from_slice(&json).map_err(|e| {
            TapectlError::Other(format!(
                "volume \"{}\": the frozen layout at {} is unparseable: {e}",
                Self::label_for_refusal(conn, volume_id),
                sidecar.display()
            ))
        })?;

        // `slice_write_id`, exactly as `plan` built it: it inserted one
        // `write_positions` row per slice entry, keyed by the owning unit's
        // write_id, so reading those rows back reproduces the map without
        // needing the `BuildUnit`s (which no longer exist).
        let mut slice_write_id = HashMap::new();
        for (write_id, _) in &write_ids {
            let mut stmt =
                conn.prepare("SELECT stage_slice_id FROM write_positions WHERE write_id = ?1")?;
            let ids: Vec<i64> = stmt
                .query_map(params![write_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for slice_id in ids {
                slice_write_id.insert(slice_id, *write_id);
            }
        }

        // Issue #541: every slice the frozen Layout plans must belong to a
        // row adopted here, or `run_entries` meets one it has no row for
        // (its `.expect`, on every resume) or, past the cursor, seals with
        // those units on the tape and not counted. A session's rows move
        // together; when they do not, the session is split, and it is
        // refused by name rather than continued as a subset.
        let unowned: Vec<u32> = layout
            .entries
            .iter()
            .filter_map(|e| match e.kind {
                ZoneKind::Slice { stage_slice_id }
                    if !slice_write_id.contains_key(&stage_slice_id) =>
                {
                    Some(e.position as u32)
                }
                _ => None,
            })
            .collect();
        if !unowned.is_empty() {
            if let Some(split) =
                Self::split_session(conn, volume_id, &layout.label, status, &unowned)?
            {
                return Err(split);
            }
        }

        let recorded = recorded_ending(conn, volume_id, &write_ids)?;

        Ok(Some(InterruptedSession {
            built: BuiltLayout {
                layout,
                session_dir,
            },
            volume_id,
            write_ids,
            slice_write_id,
            adopted_from_aborted: status == "aborted",
            reason: None,
            recorded,
            post_warning_bytes: None,
        }))
    }

    /// `InterruptedSession -> ResumeOutcome`, checking for interruption via
    /// the real process-global signal flag. See [`Self::resume_checking`]
    /// for the injectable form tests use.
    pub fn resume(
        self,
        conn: &Connection,
        keys: &KeyAvailability,
        slice_check: SliceCheck,
        store: &mut dyn Store,
    ) -> Result<ResumeOutcome> {
        self.resume_checking(
            conn,
            keys,
            slice_check,
            store,
            crate::signal::is_interrupted,
        )
    }

    /// The end of a resume's refusal that wrote nothing: the state the
    /// session's rows are really in. An adopted `aborted` session (#280) is
    /// not `interrupted`; its rows stay `aborted`.
    fn nothing_written(&self) -> &'static str {
        if self.adopted_from_aborted {
            "Nothing was written; the session's `writes` rows stay `aborted` and the sealed \
             cartridge is untouched."
        } else {
            "Nothing was written; the session stays `interrupted`."
        }
    }

    /// Resume the same session against the same tape —
    /// `docs/design/layout-session.md`'s Resume rule, verbatim: revalidate
    /// the Layout (staged slices present at their recorded size — full-hashed
    /// only under `slice_check` = [`SliceCheck::FullHash`]; frozen generated
    /// zones re-hash byte-identical, always), rewind, read file 0, require ID-thunk identity match
    /// (label + uuid) — mismatch = divergence = quarantine, not overwrite —
    /// then the two-case cursor rule
    /// (`write_positions.stage_slice_id` is NOT NULL, so only slices have
    /// cursor rows): if zero slices are recorded `written`, restart from
    /// BOT (the front zone regenerates byte-identical from the frozen
    /// staging files); if ≥1 slice is written, reposition to
    /// `front_zone_len + written_slices` (both terms exact) and continue.
    /// The absent seal marker confirms the tape is legitimately unsealed.
    /// A PRESENT seal marker does not automatically mean divergence any
    /// more (ADR-0012's 2026-09-21 amendment, issues #260/#267): if
    /// [`resume_reconfirm_eligible`]'s three conditions all hold — File 0's
    /// identity matches, its own recorded seal pointer agrees with this
    /// session's Layout, and that pointer genuinely parses as a seal marker
    /// — this is exactly what THIS session's own `seal()` left behind, and
    /// resume skips straight to re-entering `confirm` instead of
    /// quarantining. Any of the three failing keeps the original rule:
    /// mismatch = divergence = quarantine, not overwrite. A seal this
    /// tapectl must not interpret (§1.2 rule 1), found where the first two
    /// hold, is refused, naming its requirement: neither re-confirmed nor
    /// quarantined (#649 P5). So is a matching File 0 that states such a
    /// requirement, on a tape with no seal recorded (#649 P4).
    ///
    /// Caller note: this requires only that `self` carry a valid
    /// `BuiltLayout`, however it was sourced — either the same in-memory
    /// session value `execute` returned (a caught SIGINT within one process,
    /// or a test), or one rebuilt from durable state by
    /// [`Self::rehydrate`] after an actual process restart. Rehydration
    /// re-reads the ORIGINAL `session_dir`'s frozen files and never calls
    /// `build()` again, which is not reproducible
    /// (`ContentSource::Materialized`'s doc comment); `write::volume_resume`
    /// is the CLI orchestrator around it.
    pub fn resume_checking(
        self,
        conn: &Connection,
        keys: &KeyAvailability,
        slice_check: SliceCheck,
        store: &mut dyn Store,
        is_interrupted: impl FnMut() -> bool,
    ) -> Result<ResumeOutcome> {
        self.resume_rechecking_blank(conn, keys, slice_check, store, is_interrupted, &mut || {
            Ok(())
        })
    }

    /// [`InterruptedSession::resume_checking`], with `on_blank` asked before
    /// a resume writes to a tape that reads BLANK (ADR-0012 item 365, Q9,
    /// review 15 G3-2): a blank tape has no File 0 to show it is this
    /// volume's cartridge, so `volume resume` reads the chip again there,
    /// after the drive is open, and refuses a serial that is not the one its
    /// contact was corroborated by. An `Err` from it refuses, nothing written.
    pub fn resume_rechecking_blank(
        self,
        conn: &Connection,
        keys: &KeyAvailability,
        slice_check: SliceCheck,
        store: &mut dyn Store,
        mut is_interrupted: impl FnMut() -> bool,
        on_blank: &mut dyn FnMut() -> Result<()>,
    ) -> Result<ResumeOutcome> {
        // 1. Revalidate: staged slices present at their recorded size (and
        // full-hashed under `--prewrite-hash`), frozen zones re-hash
        // byte-identical (re-runs the same tri-layer-L1 + materialized-zone
        // checks `into_validated` ran originally). Without the full hash a
        // slice that rotted in staging is caught by L2 during the resumed
        // execute, exactly as on a fresh write. Failure here NEVER
        // auto-aborts (issue #94): it reports and leaves the session
        // `interrupted`, so a later `resume` can still adopt it.
        //
        // `docs/design/layout-session.md`'s Aborted row says a resume
        // revalidation failure aborts only when it fails *unrecoverably* —
        // and nothing here can judge that. `LayoutError::SliceFileMissing`
        // and `MaterializedZoneMissing` cannot distinguish "staging
        // filesystem is temporarily unmounted" (transient) from "the file was
        // deleted" (terminal); the fact that decides it is not carried by the
        // variant, so no classification table can be written. The asymmetry
        // settles the default: treating a terminal failure as retryable costs
        // the operator one extra command, while treating a transient failure
        // as terminal permanently abandons a good tape and forces a full
        // re-stage and re-write. So the operator — who knows whether the disk
        // is unmounted or wiped — judges "unrecoverably", via
        // `tapectl volume abort`.
        let phase = crate::progress::phase("revalidate", None);
        let revalidated = self.built.validate(keys, slice_check);
        if revalidated.is_ok() {
            phase.done();
        }
        if let Err(errs) = revalidated {
            // #404's follow-up: a signal stopped `--prewrite-hash`'s full
            // read. That is a stop, not a finding about the slices: nothing
            // was compared past that point, nothing was written, and the
            // session keeps the state it had, so the answer is to run the
            // resume again — not to "fix the cause" or abort.
            if let Some(stop) = LayoutError::interruption(&errs) {
                return Err(TapectlError::Interrupted(format!(
                    "volume resume: {stop}, before anything was written — the session keeps \
                     its state and the cartridge is untouched. Run `tapectl volume resume {}` \
                     again",
                    self.built.layout.label
                )));
            }
            let detail = errs
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            // An adopted `aborted` session (#280) is not in `interrupted`
            // and `volume abort` refuses it (it selects only unfinished
            // rows), so neither may be claimed or named for it.
            if self.adopted_from_aborted {
                return Err(TapectlError::Other(format!(
                    "volume resume: revalidation failed, so nothing was written — the session's \
                     `writes` rows stay `aborted` and the sealed cartridge is untouched. Causes: \
                     {detail}. Re-entering confirm on the recorded seal needs this session's \
                     frozen staging files and keys present; fix the cause (an unmounted staging \
                     filesystem or a temporarily absent key are indistinguishable here from \
                     permanent loss) and run `tapectl volume resume {}` again. If the inputs \
                     are genuinely gone, this volume cannot be re-confirmed; copy its data to \
                     another volume if it must count as a copy.",
                    self.built.layout.label
                )));
            }
            // Item 350 Q44's residual (review round 2): a staged slice gone
            // from staging that a sealed copy holds (that very row) is read
            // back from it, and the resume then sends it from where the
            // catalog records it ([`Self::follow_read_back`]). Not for a
            // session whose seal is recorded, which sends nothing.
            let label = &self.built.layout.label;
            let missing_rows: Vec<i64> = self
                .built
                .layout
                .entries
                .iter()
                .filter_map(|entry| match (&entry.kind, &entry.source) {
                    (ZoneKind::Slice { stage_slice_id }, ContentSource::Staged(path))
                        if errs.iter().any(
                            |e| matches!(e, LayoutError::SliceFileMissing(p) if p == path),
                        ) =>
                    {
                        Some(*stage_slice_id)
                    }
                    _ => None,
                })
                .collect();
            let read_back = if self.confirm_only(conn)? {
                None
            } else {
                read_back_of_rows(conn, &missing_rows)?
            };
            let gone = match read_back {
                None => format!(
                    "; or, if the inputs are genuinely gone, abandon the session deliberately \
                     with `tapectl volume abort {label}`."
                ),
                Some(read_back) => {
                    let others = errs
                        .iter()
                        .any(|e| !matches!(e, LayoutError::SliceFileMissing(_)));
                    format!(
                        ". A sealed copy holds each staged slice found missing: if one is \
                         genuinely gone, read it back with `{read_back}`, which restores the \
                         same ciphertext to a path of its own that the catalog records, then \
                         run `tapectl volume resume {label}`, which sends it from there, \
                         checked against the hash the session recorded.{}",
                        if others {
                            format!(
                                " If the other inputs are genuinely gone, abandon the session \
                                 deliberately with `tapectl volume abort {label}`."
                            )
                        } else {
                            String::new()
                        }
                    )
                }
            };
            return Err(TapectlError::Other(format!(
                "volume resume: revalidation failed, so nothing was written and the session was \
                 left untouched in the `interrupted` state — the cartridge is unharmed. Causes: \
                 {detail}. Fix the cause (a staging filesystem that is not mounted, or a key \
                 that is temporarily absent, are both transient and are indistinguishable here \
                 from permanent loss) and run `tapectl volume resume {label}` again{gone}"
            )));
        }

        // 2+2b. File-0 identity, then (independently) the seal-marker
        // absence check — `docs/design/layout-session.md`'s Resume rule: "The
        // absent seal marker confirms the tape is legitimately unsealed
        // (safe to resume, not an append to a sealed volume)" — so a seal
        // marker that IS present means this tape is finished and resuming
        // would append to a sealed volume, which ADR-0003 forbids outright.
        // This is not hypothetical: `recover_orphaned_sessions` sweeps a
        // crashed `in_progress` session to `interrupted` (resumable), and a
        // crash during confirm — i.e. AFTER seal() wrote the marker — lands
        // exactly here. The File-0 identity check alone cannot catch it: the
        // identity genuinely matches, because it genuinely is the same tape.
        // Both checks are [`check_tape_contact`] (#27) — shared verbatim with
        // the fresh-write path so the two cannot drift apart.
        let seal_position = self
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .map(|e| e.position as u32);
        let phase = crate::progress::phase("identify", None);
        let (contact, facts) = contact_report(
            store,
            &self.built.layout.label,
            &self.built.layout.volume_uuid,
            seal_position,
        );
        phase.done();
        // #420 step 1 (`layout-session.md`, "Resume after a crash past the
        // warning"): a recorded seal re-enters confirm with the ending
        // `volumes.ended_after` records (NULL: full), and owes the readback
        // past the warning when the warning was recorded.
        let recorded_ending = Ending::from_recorded(self.recorded.ended_after);
        let warning_in_data = self.recorded.warning_at.is_some();
        // Issue #403: whatever this contact already read at the seal's
        // position goes to confirm, so a re-confirming resume locates the
        // seal once, not again for the chain walk — but only bytes read
        // where this ending puts the seal (#420: M, or K+1).
        let seal_bytes_for =
            |ending: Ending| seal_position.and_then(|p| facts.seal_bytes(ending.seal_position(p)));
        let seal_bytes = seal_bytes_for(recorded_ending);
        let reads_blank = matches!(contact, ContactOutcome::Blank);
        match contact {
            ContactOutcome::Blank | ContactOutcome::Matches => {
                // ADR-0012's 2026-09-21 correction "the seal is RECORDED,
                // not inferred" (issue #277). Both `Blank` and `Matches`
                // are reached whenever the seal position at the end of
                // this session's own Layout does not read as a parseable
                // seal marker — and that happens both when it genuinely
                // never got one (a real resume of a still-unsealed tape)
                // AND when THIS session's own `seal()` already wrote one
                // but this read attempt failed (`MismatchKind::SealUnreadable`
                // is exactly what produces an `Inconclusive` confirm, so a
                // resume after that always meets this shape). Those two
                // cases must never be told apart by guessing from the tape:
                // `volumes.sealed_at` (migration 018) is the recorded fact.
                // Sealed already → re-enter confirm; never reposition or
                // seal again — the same terminal shape as the
                // `AlreadySealed` arm's own `Confirming` outcome below, just
                // reached without a readable seal marker to probe.
                if seal_recorded(conn, self.volume_id)? {
                    return Ok(ResumeOutcome::Confirming(SealedPending {
                        built: self.built,
                        volume_id: self.volume_id,
                        write_ids: self.write_ids,
                        // The seal is recorded but did not read just now:
                        // the gate goes first, so an unreadable seal is
                        // found at one read, not after the whole pass.
                        seal_order: ReadOrder::SealFirst,
                        seal_bytes,
                        ending: recorded_ending,
                        warning_in_data,
                    }));
                }
                // sealed_at is NULL: the seal is still genuinely owed, and
                // what follows writes. #649 P4 (ADR-0012 item 345): a File 0
                // whose identity matches but which states a feature this
                // tapectl does not know (`volume-format-v3.md` §1.2 rule 1)
                // is refused first, in the words every reader refuses it
                // with; never written past, never quarantined. (`Blank` read
                // no File 0, so there is nothing to ask.)
                if let Some(file0) = facts.file0() {
                    if let Err(why) =
                        format::check_id_thunk_readable(&String::from_utf8_lossy(file0))
                    {
                        return Err(TapectlError::Other(format!(
                            "volume resume: {why}. {}",
                            self.nothing_written()
                        )));
                    }
                }
                // Item 365 (Q9): a blank tape writes from BOT with nothing
                // on it to say whose cartridge it is: the caller's check.
                if reads_blank {
                    on_blank()?;
                }
                // Fall through to the two-case cursor rule exactly as
                // before.
            }
            ContactOutcome::FileZeroUnreadable { error } => {
                // Issue #400. A sealed session only re-enters confirm, which
                // reads and never writes — the same answer `Blank` gets
                // above, and the one a resume of a sealed tape with a bad
                // File 0 always had.
                if seal_recorded(conn, self.volume_id)? {
                    return Ok(ResumeOutcome::Confirming(SealedPending {
                        built: self.built,
                        volume_id: self.volume_id,
                        write_ids: self.write_ids,
                        // Nothing on this tape read just now: the gate goes
                        // first, as for a recorded seal that did not read.
                        seal_order: ReadOrder::SealFirst,
                        seal_bytes,
                        ending: recorded_ending,
                        warning_in_data,
                    }));
                }
                // An unsealed one would write. A read error is not proof
                // the tape is blank — it may be this session's own File 0
                // on a drive that needs cleaning, or another cartridge — and
                // not proof of divergence either, so neither the rewrite
                // nor a quarantine: refuse, change nothing, and let the
                // operator resume again once the drive reads.
                return Err(TapectlError::Other(format!(
                    "volume resume: File 0 of the loaded cartridge could not be read ({error}), \
                     and the tape is not provably blank, so tapectl cannot confirm it is \
                     volume \"{}\" and will not write to it (ADR-0003). Nothing was written; \
                     the session stays `interrupted`. Check the drive (clean it, reseat the \
                     cartridge) and that the right cartridge is loaded, then run `tapectl \
                     volume resume {}` again.",
                    self.built.layout.label, self.built.layout.label
                )));
            }
            ContactOutcome::SealUnreadable { position, error } => {
                // Issue #460. A seal that cannot be read is not a seal that
                // is absent: the tape does not end before it, so it may be
                // this session's own `seal()` -- or a sealed volume that is
                // not this session's at all.
                //
                // RECORDED: the same answer `Blank` and `Matches` always
                // gave a seal that did not read (those are how an
                // unreadable seal reached this point before): confirm reads
                // and never writes, and reads the seal first, so a seal that
                // is still unreadable is found at one read.
                if seal_recorded(conn, self.volume_id)? {
                    return Ok(ResumeOutcome::Confirming(SealedPending {
                        built: self.built,
                        volume_id: self.volume_id,
                        write_ids: self.write_ids,
                        seal_order: ReadOrder::SealFirst,
                        seal_bytes,
                        ending: recorded_ending,
                        warning_in_data,
                    }));
                }
                // NOT recorded: whether `seal()` already ran is exactly what
                // this read cannot tell. Resuming would reposition and seal
                // again, over a tape that may already be sealed (ADR-0003),
                // and a read that failed is no finding about the medium, so
                // neither the rewrite nor a quarantine: refuse, change
                // nothing, and let the operator run the resume again once
                // the drive reads.
                return Err(TapectlError::Other(format!(
                    "volume resume: the seal marker could not be read at tape position \
                     {position} ({error}), and the medium does not show that the tape ends \
                     before it. The catalog has not recorded that this volume was sealed, so \
                     tapectl cannot tell whether the seal was written; writing now could \
                     overwrite a sealed volume, and --force cannot override this. Nothing was \
                     written; the session stays `interrupted`. Check the drive (clean it, \
                     reseat the cartridge) and that the right cartridge is loaded, then run \
                     `tapectl volume resume {}` again. If the drive reads other tapes, \
                     `tapectl volume verify {}` on this cartridge says what it holds.",
                    self.built.layout.label, self.built.layout.label
                )));
            }
            contact @ (ContactOutcome::IdentityMismatch { .. } | ContactOutcome::EmptyFileZero) => {
                // Issue #327: an empty File 0 at resume is divergence too —
                // this session wrote a real ID thunk there. It quarantines
                // exactly as an unparseable File 0 does (`found: None`).
                let found = match contact {
                    ContactOutcome::IdentityMismatch { found } => found,
                    _ => None,
                };
                // ADR-0012's 2026-09-17 amendment (issue #242): this is a
                // catalog fact tapectl OBSERVED, never one the operator
                // chose -- so it moves `observed_condition`, not `status`.
                // The operator's own status (e.g. a terminal `retired`) is
                // never overwritten by this write.
                return Ok(ResumeOutcome::Quarantined(record_quarantine(
                    conn,
                    self.volume_id,
                    &self.built.layout.label,
                    &self.write_ids,
                    QuarantineReason::IdentityMismatch {
                        expected_label: self.built.layout.label.clone(),
                        expected_uuid: self.built.layout.volume_uuid.clone(),
                        found,
                    },
                )?));
            }
            // Another layout's File 0 (#560, #586): this session wrote a
            // Layout 3 File 0 there, and what is there now is not it. It
            // quarantines as a mismatch does, and says what it found: the
            // layout and label File 0 states (§7.6), never "corrupt".
            ContactOutcome::OtherLayout(other) => {
                return Ok(ResumeOutcome::Quarantined(record_quarantine(
                    conn,
                    self.volume_id,
                    &self.built.layout.label,
                    &self.write_ids,
                    QuarantineReason::OtherLayout {
                        expected_label: self.built.layout.label.clone(),
                        expected_uuid: self.built.layout.volume_uuid.clone(),
                        other,
                    },
                )?));
            }
            ContactOutcome::AlreadySealed {
                seal_position: found_seal_position,
            } => {
                // ADR-0012's 2026-09-21 amendment (issues #260/#267): an
                // already-sealed tape at resume is not automatically
                // divergence — it is exactly what THIS session's own
                // `seal()` call left behind if confirm was interrupted or
                // ended `Inconclusive`. Re-enter confirm instead of
                // quarantining, but ONLY if all three of
                // `resume_reconfirm_eligible`'s conditions hold, none
                // inferred from merely reaching this arm:
                // `check_tape_contact` reports this same shape for a
                // genuinely FOREIGN sealed tape too (its own seal probe runs
                // "whether or not the identity matched", issue #208).
                let ending = match resume_reconfirm_eligible(
                    &facts,
                    &self.built.layout.label,
                    &self.built.layout.volume_uuid,
                    seal_position,
                ) {
                    Reconfirm::Confirm(ending) => Some(ending),
                    // #649 P5 (ADR-0012 item 345): this session's own tape,
                    // sealed by a seal this tapectl must not interpret, at
                    // the planned position or before it. Refused before
                    // anything is recorded, in the readers' words; never
                    // re-confirmed, never quarantined.
                    Reconfirm::Refuse(why) => {
                        return Err(TapectlError::Other(format!(
                            "volume resume: {why}. {}",
                            self.nothing_written()
                        )));
                    }
                    Reconfirm::Quarantine => None,
                };
                if let Some(ending) = ending {
                    // #420: the already-sealed path takes the ending from
                    // the seal's own bytes (step 2), whatever the catalog
                    // recorded.
                    let seal_bytes = seal_bytes_for(ending);
                    // Issue #460: this tape IS this session's sealed tape, so
                    // the fact `finish_session` records where `seal()`
                    // returns is recorded here too -- by a process that died
                    // between the two it never was, and a later resume that
                    // cannot read the seal would be told it is still owed.
                    record_seal_found_at_resume(
                        conn,
                        self.volume_id,
                        seal_bytes.as_deref(),
                        ending,
                    )?;
                    return Ok(ResumeOutcome::Confirming(SealedPending {
                        built: self.built,
                        volume_id: self.volume_id,
                        write_ids: self.write_ids,
                        // `resume_reconfirm_eligible` has just parsed a seal
                        // marker at this session's own seal position, so it
                        // is read last, in the forward pass (issue #397).
                        seal_order: ReadOrder::SealLast,
                        seal_bytes,
                        ending,
                        warning_in_data,
                    }));
                }

                // Any of the three conditions failing keeps today's
                // behaviour exactly. Same reasoning as the
                // `IdentityMismatch` arm just above (issue #242): an
                // observed fact, not an operator choice.
                return Ok(ResumeOutcome::Quarantined(record_quarantine(
                    conn,
                    self.volume_id,
                    &self.built.layout.label,
                    &self.write_ids,
                    QuarantineReason::AlreadySealed {
                        seal_position: found_seal_position,
                    },
                )?));
            }
        }

        // ADR-0012's 2026-09-23 amendment (#280): an adopted `aborted`
        // session was admitted only because its seal is recorded, so the
        // `Blank | Matches` arm above has already returned `Confirming` and
        // the other two arms returned `Quarantined`. Reaching the write
        // phase here would mean `sealed_at` vanished between admission and
        // now; refuse rather than write to a cartridge ADR-0003 says is
        // immutable.
        if self.adopted_from_aborted {
            return Err(TapectlError::Other(format!(
                "volume resume: volume \"{}\" was adopted from an aborted session because its \
                 seal is recorded, but the catalog no longer records that seal. Refusing to \
                 write: a sealed tape is never rewritten (ADR-0003). Nothing was written.",
                self.built.layout.label
            )));
        }

        // #420 step 3 (`layout-session.md`, "Resume after a crash past the
        // warning"): no seal is recorded or on the tape, and the early
        // warning is — the ending was decided. Resume writes no data entry:
        // it seals at P = min(K+1, the files on the medium); except (#531)
        // when a refusal under Logical Block Protection after the warning
        // left a position at or before K `pending`, which it writes again
        // first and then seals at K+1.
        if let Some(warned_at) = self.recorded.warning_at {
            return self.seal_after_recorded_warning(conn, store, warned_at);
        }

        // 3. Two-case cursor rule (`write_positions.stage_slice_id` is NOT
        // NULL, so only slice entries ever have a cursor row): zero slices
        // written => restart from BOT (index 0); >=1 written => reposition
        // to front_zone_len + written_slices (both terms exact — the first
        // slice's Layout position, and the DB's own count of 'written' rows).
        let cursor = self.resume_cursor(conn)?;

        // Issue #403: the catalog's cursor is not the last word. Every file
        // but the seal ends with an IMMEDIATE filemark, so a power loss or a
        // bus reset can leave the tape short of what was recorded `written`.
        // Resume continues from what the medium really holds when that is
        // less — never forward of the catalog — and the positions past it
        // go back to `pending`, to be written again.
        let phase = crate::progress::phase("positioning", None);
        let start_index = store.reposition_at_most(cursor as u32)? as usize;
        phase.done();
        // Issue #408 (ADR-0012, 2026-10-07 item 20): from here the resume
        // changes the session — positions demoted, rows `in_progress`,
        // files written — so an error no outcome classifies leaves it
        // resumable, exit 4, never 2. Everything above wrote nothing and left
        // the session as it was.
        let label = self.built.layout.label.clone();
        let in_session = |e: TapectlError| e.in_write_session(&label);
        if start_index < cursor {
            tracing::warn!(
                catalog_cursor = cursor,
                medium_files = start_index,
                "the tape holds fewer files than the catalog recorded written; resuming from \
                 the medium's count"
            );
            crate::progress::log(&format!(
                "the tape holds {start_index} file(s) where the catalog recorded {cursor} \
                 written; resuming from file {start_index}"
            ));
            demote_positions_from(conn, &self.write_ids, start_index).map_err(in_session)?;
        }

        for (write_id, _) in &self.write_ids {
            conn.execute(
                "UPDATE writes SET status = 'in_progress' WHERE id = ?1",
                params![write_id],
            )
            .map_err(|e| in_session(e.into()))?;
        }

        let outcome = run_entries(
            conn,
            store,
            self.built,
            self.volume_id,
            self.write_ids,
            self.slice_write_id,
            start_index,
            // The park hook fires only at `start_index` 0: a resume that
            // continues past a written slice never parks, but one whose
            // session wrote no slice yet starts at 0 and parks like a fresh
            // execute when the test variable is set. A test hook only.
            &mut is_interrupted,
            park_marker_from_env(),
            self.post_warning_bytes,
        )
        .map_err(in_session)?;
        Ok(outcome.into())
    }

    /// Step 3 of `layout-session.md`'s "Resume after a crash past the
    /// warning": the `write_early_warning` event recorded the warning in data
    /// slice `warned_at` (K), and neither the catalog nor the tape holds a
    /// seal. Counts the files on the medium by filemarks
    /// ([`Store::reposition_at_most`]`(K+1)`, which never moves past K+1):
    /// N. The seal goes at P = min(K+1, N), `ended_after = P-1`, and no data
    /// entry is written:
    /// - P-1 before the first data slice: abort;
    /// - P-1 = M-1 (only when K was M-1): the full seal at M;
    /// - otherwise the short seal at P.
    ///
    /// When P-1 is below K (the medium lost files the catalog recorded
    /// written, #403) the positions from P go back to `pending`, the seal
    /// states P-1, and the session log names both numbers; no second event is
    /// written. A seal torn by the crash and counted at K+1 is replaced: a
    /// write at a position ends the recorded data there.
    ///
    /// The one exception to "no data entry" (#531): when a refusal under
    /// Logical Block Protection was recorded after the warning and a position
    /// at or before K is `pending`, the seal is bounded by the first such
    /// position as well as by the medium, and [`Self::resend_then_seal`]
    /// writes the files from there to K again before the seal at K+1.
    fn seal_after_recorded_warning(
        self,
        conn: &Connection,
        store: &mut dyn Store,
        warned_at: u32,
    ) -> Result<ResumeOutcome> {
        let planned_seal = planned_seal_position(&self.built.layout)?;
        let label = self.built.layout.label.clone();
        let in_session = |e: TapectlError| e.in_write_session(&label);
        let decided = warned_at.saturating_add(1).min(planned_seal);
        // #531: a refusal under Logical Block Protection after the warning
        // (item 174's retry, at the seal or in its re-send) may have left a
        // file at or before K not whole, and the catalog marks it `pending`.
        // Then the medium alone does not bound the seal: the first such
        // position does too, and the resume writes again from there before
        // it seals (`Self::resend_then_seal`).
        let owed = if self.recorded.refusal_after_warning {
            first_pending_at_or_before(conn, &self.write_ids, warned_at)?
        } else {
            None
        };
        let phase = crate::progress::phase("positioning", None);
        let seal_at = store.reposition_at_most(owed.map_or(decided, |p| p.min(decided)))?;
        phase.done();
        if owed.is_some() {
            return self.resend_then_seal(conn, store, warned_at, planned_seal, seal_at);
        }

        let ended_after = seal_at.checked_sub(1);
        let at = ended_after.and_then(|k| {
            self.built
                .layout
                .entries
                .iter()
                .find(|e| e.position as u32 == k)
        });
        let Some(ended_after) =
            ended_after.filter(|_| at.is_some_and(|e| matches!(e.kind, ZoneKind::Slice { .. })))
        else {
            // W6: a tape that ends inside its metadata holds no unit.
            let reason = format!(
                "the drive's early warning was recorded in tape file {warned_at}, but the tape \
                 holds only {seal_at} file(s), so a seal now would end it before its first data \
                 slice: a tape that ends inside its metadata holds no unit (volume-format-v3.md \
                 §5.2 W6). The session aborts and the tape is left unsealed; write these units \
                 to another cartridge"
            );
            crate::progress::log(&reason);
            mark_writes(conn, &self.write_ids, "aborted").map_err(in_session)?;
            return Ok(ResumeOutcome::Aborted(AbortedSession {
                volume_id: self.volume_id,
                reason,
            }));
        };
        let ending = if ended_after + 1 == planned_seal {
            Ending::Full
        } else {
            Ending::Short { ended_after }
        };
        if ended_after < warned_at {
            tracing::warn!(
                warned_at,
                ended_after,
                "the tape holds fewer files than the catalog recorded written past the early \
                 warning; sealing after the last file it holds"
            );
            crate::progress::log(&format!(
                "the early warning was recorded in file {warned_at}, but the tape holds \
                 {seal_at} file(s); sealing at file {seal_at} with ended_after = {ended_after}"
            ));
            demote_positions_from(conn, &self.write_ids, seal_at as usize).map_err(in_session)?;
        } else {
            crate::progress::log(&format!(
                "the early warning was recorded in file {warned_at}; resuming to the seal at file \
                 {} with no further data slice",
                ending.seal_position(planned_seal)
            ));
        }
        for (write_id, _) in &self.write_ids {
            conn.execute(
                "UPDATE writes SET status = 'in_progress' WHERE id = ?1",
                params![write_id],
            )
            .map_err(|e| in_session(e.into()))?;
        }
        Ok(ResumeOutcome::Ready(ReadyToSeal {
            built: self.built,
            volume_id: self.volume_id,
            write_ids: self.write_ids,
            ending,
            warning_in_data: true,
            lbp_retried: false,
            run_first_position: seal_at,
        }))
    }

    /// #531, inside step 3 of "Resume after a crash past the warning": a
    /// refusal under Logical Block Protection came after the recorded
    /// warning in data slice K, and left tape files from `from` (the first
    /// `pending` position at or before K, bounded by the files on the
    /// medium; the store stands at its start) not whole. Item 174's rule
    /// applies: the files from `from` to K are written again from staging,
    /// each verified as a fresh write is, and only then is the session
    /// ready to seal where the warning decided (K+1, or M when K was M-1).
    /// The run has its own one retry (item 174's applied reading): a
    /// refusal in the re-send returns to the file the drive's position is
    /// in and writes on; a second, or a retry that cannot be made, leaves
    /// the session resumable with no seal written (invariant 1). The
    /// confirm that follows is the full one ([`tier_after_lbp_refusals`],
    /// item 186), whatever was asked.
    fn resend_then_seal(
        self,
        conn: &Connection,
        store: &mut dyn Store,
        warned_at: u32,
        planned_seal: u32,
        from: u32,
    ) -> Result<ResumeOutcome> {
        let label = self.built.layout.label.clone();
        let in_session = |e: TapectlError| e.in_write_session(&label);
        let seal_at = warned_at.saturating_add(1).min(planned_seal);
        let ending = if seal_at == planned_seal {
            Ending::Full
        } else {
            Ending::Short {
                ended_after: warned_at,
            }
        };
        crate::progress::say(&format!(
            "the early warning was recorded in tape file {warned_at}, and a write the drive \
             refused with Logical Block Protection armed after it left tape file {from} not \
             whole: writing tape files {from} to {warned_at} again from staging before the seal \
             at tape file {seal_at} (ADR-0012 item 174)"
        ));
        demote_positions_from(conn, &self.write_ids, from as usize).map_err(in_session)?;
        for (write_id, _) in &self.write_ids {
            conn.execute(
                "UPDATE writes SET status = 'in_progress' WHERE id = ?1",
                params![write_id],
            )
            .map_err(|e| in_session(e.into()))?;
        }
        let mut retried = false;
        let mut start = from;
        while let Some((at, refused)) = resend_entries(
            conn,
            store,
            &self.built.layout,
            self.volume_id,
            &self.write_ids,
            start,
            seal_at,
            !retried,
        )
        .map_err(in_session)?
        {
            if retried {
                return Err(in_session(TapectlError::LbpRefusal(second_refusal(
                    at, &refused,
                ))));
            }
            start = retry_from_refusal(
                conn,
                store,
                &self.built.layout,
                self.volume_id,
                &self.write_ids,
                from,
                at,
            )
            .map_err(|why| {
                in_session(TapectlError::LbpRefusal(format!(
                    "the write of tape file {at}: {} It was not retried: {why}. \
                     {CHECK_THE_DRIVE_PATH}",
                    as_sentence(&refused)
                )))
            })?;
            retried = true;
        }
        Ok(ResumeOutcome::Ready(ReadyToSeal {
            built: self.built,
            volume_id: self.volume_id,
            write_ids: self.write_ids,
            ending,
            warning_in_data: true,
            lbp_retried: retried,
            run_first_position: from,
        }))
    }
}

/// The slices a `volume resume` sends: see
/// `InterruptedSession::resume_send_scope`.
struct ResumeSendScope {
    /// The catalog cursor, an index into the Layout's content entries.
    cursor: usize,
    /// `None`: nothing is sent (a recorded warning, no refusal after it).
    /// `Some(None)`: everything from the cursor on. `Some(Some((from, to)))`:
    /// only the positions `from..=to`, from the cursor on.
    positions: Option<Option<(u32, u32)>>,
}

impl ResumeSendScope {
    fn sends_nothing(&self) -> bool {
        self.positions.is_none()
    }

    /// Whether the entry at content `index` and tape file `position` is sent.
    fn sends(&self, index: usize, position: impl TryInto<u32>) -> bool {
        let Some(range) = self.positions else {
            return false;
        };
        if index < self.cursor {
            return false;
        }
        match (range, position.try_into()) {
            (Some((from, to)), Ok(p)) => p >= from && p <= to,
            (Some(_), Err(_)) => false,
            (None, _) => true,
        }
    }
}

/// The first Layout position at or before `at` among this session's slice
/// positions recorded `pending` (#531): a file the catalog does not hold
/// whole on the tape.
fn first_pending_at_or_before(
    conn: &Connection,
    write_ids: &[(i64, i64)],
    at: u32,
) -> Result<Option<u32>> {
    let mut first: Option<u32> = None;
    for (write_id, _) in write_ids {
        let p: Option<i64> = conn.query_row(
            "SELECT MIN(CAST(position AS INTEGER)) FROM write_positions
             WHERE write_id = ?1 AND status = 'pending' AND CAST(position AS INTEGER) <= ?2",
            params![write_id, i64::from(at)],
            |r| r.get(0),
        )?;
        if let Some(p) = p {
            let p = p as u32;
            first = Some(first.map_or(p, |f| f.min(p)));
        }
    }
    Ok(first)
}

impl ReadyToSeal {
    /// `ReadyToSeal -> SealedPending`. Regenerates the seal marker with the
    /// REAL `sealed_at` (the frozen placeholder from `build()` was sized
    /// only), asserts its byte length equals the frozen placeholder's exactly
    /// (if this ever fires, the placeholder-sizing trick broke — see
    /// `layout::generate_seal_marker`'s doc comment), and writes it with
    /// `sync=true` (the only entry in the whole session that uses a
    /// synchronous filemark).
    pub fn seal(self, store: &mut dyn Store) -> Result<SealedPending> {
        let marker = self.seal_marker()?;
        execute_seal(store, &marker)?;
        Ok(self.sealed(&*store))
    }

    /// [`Self::seal`] for the write session itself — `write::finish_session`,
    /// its one production caller — with ADR-0012 item 174's retry (#388): when
    /// the drive refuses a write with Logical Block Protection armed — the
    /// seal's own blocks, or a block of an earlier file whose refusal st and
    /// the drive deferred to the seal's synchronous filemark — and this run
    /// has not retried yet, the session returns to the planned start of the
    /// file holding the first block the drive did not accept, writes every
    /// file from there again from staging (each through the same verified
    /// pipeline, its hash restarted, every block's CRC fresh), and then the
    /// seal. Nothing of the seal is recorded until it returns `Ok`, as
    /// before. A second refusal, or a retry that cannot be made, is an
    /// error that leaves the session resumable (`finish_session`'s
    /// `in_write_session`), the files the drive's position shows unwritten
    /// demoted to `pending` first.
    pub fn seal_with_retry(
        self,
        conn: &Connection,
        store: &mut dyn Store,
    ) -> Result<SealedPending> {
        let marker = self.seal_marker()?;
        let first = match execute_seal(store, &marker) {
            Ok(()) => return Ok(self.sealed(&*store)),
            Err(e @ TapectlError::LbpRefusal(_)) => e,
            Err(e) => return Err(e),
        };
        let planned = planned_seal_position(&self.built.layout)?;
        let seal_at = self.ending.seal_position(planned);
        // ADR-0012 item 186: every refusal the seal meets is on the volume
        // the moment it is met, before item 174 asks the drive's position,
        // demotes or repositions.
        let label = &self.built.layout.label;
        record_lbp_refusal(conn, self.volume_id, label, seal_at, !self.lbp_retried)?;
        if self.lbp_retried {
            // The run's one retry (item 174) went to an earlier refusal.
            // The files from the one the drive's position is in are not
            // whole either (#531): back to `pending`, as in every other
            // refusal exit, so a resume writes them again.
            if let Some(again) =
                locate_refused_file(store, &self.built.layout, self.run_first_position, seal_at)
            {
                demote_positions_from(conn, &self.write_ids, again as usize)?;
            }
            return Err(TapectlError::LbpRefusal(second_refusal(seal_at, &first)));
        }
        let from = retry_from_refusal(
            conn,
            store,
            &self.built.layout,
            self.volume_id,
            &self.write_ids,
            self.run_first_position,
            seal_at,
        )
        .map_err(|why| {
            TapectlError::LbpRefusal(format!(
                "the seal at tape file {seal_at}: {} It was not retried: {why}. \
                 {CHECK_THE_DRIVE_PATH}",
                as_sentence(&first)
            ))
        })?;
        if let Some((at, refused)) = resend_entries(
            conn,
            store,
            &self.built.layout,
            self.volume_id,
            &self.write_ids,
            from,
            seal_at,
            false,
        )? {
            return Err(TapectlError::LbpRefusal(second_refusal(at, &refused)));
        }
        match execute_seal(store, &marker) {
            Ok(()) => Ok(self.sealed(&*store)),
            Err(e @ TapectlError::LbpRefusal(_)) => {
                record_lbp_refusal(conn, self.volume_id, label, seal_at, false)?;
                if let Some(again) =
                    locate_refused_file(store, &self.built.layout, self.run_first_position, seal_at)
                {
                    demote_positions_from(conn, &self.write_ids, again as usize)?;
                }
                Err(TapectlError::LbpRefusal(second_refusal(seal_at, &e)))
            }
            Err(e) => Err(e),
        }
    }

    /// The seal marker's bytes: regenerated with the REAL `sealed_at`, and
    /// checked against the frozen placeholder's length.
    fn seal_marker(&self) -> Result<String> {
        let seal_entry = self
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .ok_or_else(|| TapectlError::Other("seal: layout has no seal_marker entry".into()))?;
        let fi_entry = self
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
            .ok_or_else(|| TapectlError::Other("seal: layout has no front_index entry".into()))?;
        let fi_hash = fi_entry.sha256.clone().ok_or_else(|| {
            TapectlError::Other("seal: front_index entry has no recorded hash".into())
        })?;
        let placeholder_len = seal_entry.size_bytes.ok_or_else(|| {
            TapectlError::Other("seal: seal_marker entry has no recorded size".into())
        })?;
        // X7 (ADR-0012 item 124, `volume-format-v3.md` §1.2): the seal states
        // the `requires` File 0 states, and `build` sized the placeholder
        // with the same features. Read from the frozen File 0, so a session
        // rehydrated after a restart states it too, and never resolved again.
        let features = frozen_requires(&self.built.layout)?;

        // The embedded copy: File 3's own entry gets its real size+hash
        // (known now); the seal marker's own entry stays bare (self-reference)
        // — same construction `build()` used for the placeholder
        // (`volume-format-v3.md` §5), reconstructed here from the Layout's
        // own entries rather than carried as extra state, since
        // `layout.entries` already has everything (verified: `build.rs`'s
        // `front_index_layout_entry_carries_its_true_size_and_hash` test
        // pins that the FrontIndex LayoutEntry carries its real size+hash).
        let seal_files: Vec<layout::FrontIndexFile> = self
            .built
            .layout
            .entries
            .iter()
            .map(|e| {
                let is_seal = matches!(e.kind, ZoneKind::SealMarker);
                layout::FrontIndexFile {
                    position: e.position,
                    type_label: e.kind.type_label(),
                    size_bytes: if is_seal { None } else { e.size_bytes },
                    sha256_encrypted: if is_seal { None } else { e.sha256.clone() },
                }
            })
            .collect();

        let real_seal_bytes = match self.ending {
            Ending::Full => {
                let real = layout::generate_seal_marker_requiring(
                    &self.built.layout.label,
                    self.built.layout.entries.len() as i32,
                    &fi_hash,
                    &seal_files,
                    features,
                );
                if real.len() as u64 != placeholder_len {
                    return Err(TapectlError::Other(format!(
                        "seal: real seal marker ({} bytes) != frozen placeholder \
                         ({placeholder_len} bytes) — the placeholder-sizing trick broke; \
                         generate_seal_marker's timestamp must render at fixed width",
                        real.len()
                    )));
                }
                real
            }
            // §5: the plan's entries 0 to K (File 3's filled in), then the
            // seal's own at K+1. The Layout — File 3 — is unchanged: a short
            // seal binds the same front index a full one would have.
            Ending::Short { ended_after } => {
                let planned = seal_entry.position;
                let at_k = seal_files.iter().find(|f| f.position as u32 == ended_after);
                if ended_after + 2 > planned as u32
                    || at_k.map(|f| f.type_label) != Some("data_slice")
                {
                    return Err(TapectlError::Other(format!(
                        "seal: a short seal ends after a data slice before the last one \
                         (volume-format-v3.md §5), but ended_after = {ended_after} is {} on a \
                         Layout whose seal is planned at {planned}",
                        at_k.map_or("not a position of the Layout", |f| f.type_label)
                    )));
                }
                let through_k: Vec<layout::FrontIndexFile> = seal_files
                    .into_iter()
                    .filter(|f| f.position as u32 <= ended_after)
                    .collect();
                let real = layout::generate_short_seal_marker_requiring(
                    &self.built.layout.label,
                    ended_after as i32,
                    &fi_hash,
                    &through_k,
                    features,
                );
                // §5 "Length": never longer than the placeholder build
                // sized; never required to be equal.
                if real.len() as u64 > placeholder_len {
                    return Err(TapectlError::Other(format!(
                        "seal: the short seal ({} bytes) is longer than the frozen placeholder \
                         ({placeholder_len} bytes) build sized for the full one — \
                         volume-format-v3.md §5 says it never is",
                        real.len()
                    )));
                }
                real
            }
        };
        Ok(real_seal_bytes)
    }

    /// The session once its seal marker is on the tape.
    fn sealed(self, store: &dyn Store) -> SealedPending {
        // `layout-session.md`: a warning first seen in the seal's own blocks
        // changes nothing — the store retried them (W2), no event is
        // written, and the seal stays the kind it was. The session log says so.
        if !self.warning_in_data {
            if let Some(warning) = store.early_warning() {
                crate::progress::log(&format!(
                    "the drive's early warning came in the seal marker's own blocks ({} \
                     block write(s) refused and retried); the seal stays the {} seal it was",
                    warning.refusals,
                    match self.ending {
                        Ending::Full => "full",
                        Ending::Short { .. } => "short",
                    }
                ));
            }
        }

        SealedPending {
            built: self.built,
            volume_id: self.volume_id,
            write_ids: self.write_ids,
            // Just written, with a synchronous filemark: the head is at end
            // of data, and the confirm reads the seal last, at the end of
            // its one forward pass (issue #397).
            seal_order: ReadOrder::SealLast,
            seal_bytes: None,
            ending: self.ending,
            warning_in_data: self.warning_in_data,
        }
    }
}

/// Write the seal marker: the session's one synchronous filemark.
fn execute_seal(store: &mut dyn Store, marker: &str) -> Result<()> {
    store
        .execute(
            &mut Cursor::new(marker.as_bytes()),
            marker.len() as u64,
            true,
        )
        .map(|_| ())
}

// ── Logical Block Protection in the session (#388) ──

/// What a refusal under LBP asks of the operator before resuming (ADR-0012
/// item 174).
const CHECK_THE_DRIVE_PATH: &str = "A write the drive refuses with Logical Block Protection armed \
     is a block that changed between tapectl and the drive: check the host-to-drive path (the \
     HBA, the SAS cable and its connectors, the drive itself) before you resume";

/// The reason a second refusal in one run gives (item 174).
fn second_refusal(position: u32, e: &TapectlError) -> String {
    format!(
        "the write of tape file {position} stopped: {} This is the second write the drive \
         refused with Logical Block Protection armed in this run; the first was retried \
         (ADR-0012 item 174), and a second is not. {CHECK_THE_DRIVE_PATH}",
        as_sentence(e)
    )
}

/// A refusal's text as a sentence, so the advice can follow it: its own
/// closing period when it has one (`lbp::refusal_text` ends with one),
/// never a second.
fn as_sentence(e: &dyn std::fmt::Display) -> String {
    let text = e.to_string();
    if text.ends_with('.') {
        text
    } else {
        format!("{text}.")
    }
}

/// The planned tape file holding logical object `lba` — the drive's
/// position, counted in blocks and filemarks from the beginning of the tape
/// — by the Layout's own sizes: every file is its padded blocks and one
/// filemark, in position order. `None` past the plan, or for a Layout with
/// an unsized entry.
fn planned_file_at(layout: &Layout, lba: u64) -> Option<u32> {
    let block_size = layout.block_size.max(1);
    let mut entries: Vec<&LayoutEntry> = layout.entries.iter().collect();
    entries.sort_by_key(|e| e.position);
    let mut start = 0u64;
    for e in entries {
        let end = start + e.on_tape_bytes(block_size)? / block_size + 1;
        if lba < end {
            return Some(e.position as u32);
        }
        start = end;
    }
    None
}

/// Where a refusal left the drive, as the planned file holding the first
/// block it did not accept — only when the store can tell and the file is
/// one this run wrote, from `first` to `failed`.
fn locate_refused_file(
    store: &mut dyn Store,
    layout: &Layout,
    first: u32,
    failed: u32,
) -> Option<u32> {
    let lba = store.logical_position().ok().flatten()?;
    planned_file_at(layout, lba).filter(|f| (first..=failed).contains(f))
}

/// ADR-0012 item 174: after a write the drive refused with LBP armed, read
/// the drive's position, find the planned file holding the first block it
/// did not accept (an earlier file than `failed`, the one being sent, when
/// st and the drive wrote behind), demote that file's and every later
/// file's catalog positions to `pending` (they are not whole on the tape),
/// and return the store to its planned start (`Store::reposition_for_resume`).
/// No skip, no extra filemark, and no position of the Layout moves. The
/// file it returns to; or why it could not, in which case nothing was
/// changed and the caller leaves the session `interrupted` (#408).
#[allow(clippy::too_many_arguments)]
fn retry_from_refusal(
    conn: &Connection,
    store: &mut dyn Store,
    layout: &Layout,
    volume_id: i64,
    write_ids: &[(i64, i64)],
    first: u32,
    failed: u32,
) -> std::result::Result<u32, String> {
    let lba = match store.logical_position() {
        Ok(Some(lba)) => lba,
        Ok(None) => return Err("the store cannot tell where the drive stopped".to_string()),
        Err(e) => return Err(format!("the drive's position could not be read ({e})")),
    };
    let from = planned_file_at(layout, lba)
        .filter(|f| (first..=failed).contains(f))
        .ok_or_else(|| {
            format!(
                "the drive's position, logical object {lba}, is not in a file this run wrote \
                 (tape files {first} to {failed})"
            )
        })?;
    demote_positions_from(conn, write_ids, from as usize)
        .map_err(|e| format!("the catalog could not be updated ({e})"))?;
    store
        .reposition_for_resume(from)
        .map_err(|e| format!("returning to the start of tape file {from} failed ({e})"))?;
    let line = format!(
        "the drive refused a write with Logical Block Protection armed in tape file {failed}; \
         its position (logical object {lba}) is in tape file {from}: writing on again from the \
         start of tape file {from}, once (ADR-0012 item 174)"
    );
    crate::progress::say(&line);
    let details = format!("{{\"refused_in\": {failed}, \"position\": {lba}, \"from\": {from}}}");
    busy::retry(BusyPolicy::DEFAULT, "the LBP retry's event", || {
        crate::db::events::log_event(
            conn,
            "volume",
            volume_id,
            Some(&layout.label),
            "write_lbp_retry",
            Some("from"),
            None,
            Some(&from.to_string()),
            Some(&details),
            None,
        )
    })
    .map_err(|e| format!("the catalog could not record the retry ({e})"))?;
    Ok(from)
}

/// ADR-0012 item 186 (#388): record on the volume that the drive refused the
/// write of tape file `refused_in` with Logical Block Protection armed, the
/// moment the session meets the refusal: before item 174 asks the drive's
/// position (READ POSITION), demotes or repositions, so a process killed in
/// any of those still leaves the record. `retry_due` is whether this run's
/// one retry was still unspent then, known exactly here; whether the retry
/// was made is `write_lbp_retry`'s event. The event, never memory, is what
/// makes this session's confirm the full one, and that of every `volume
/// resume` of it ([`tier_after_lbp_refusals`]). A catalog busy past its
/// budget is an error here, as every other write of the session is.
fn record_lbp_refusal(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    refused_in: u32,
    retry_due: bool,
) -> Result<()> {
    let details = format!("{{\"refused_in\": {refused_in}, \"retry_due\": {retry_due}}}");
    busy::retry(BusyPolicy::DEFAULT, "the LBP refusal's event", || {
        crate::db::events::log_event(
            conn,
            "volume",
            volume_id,
            Some(label),
            crate::db::events::WRITE_LBP_REFUSAL,
            Some("refused_in"),
            None,
            Some(&refused_in.to_string()),
            Some(&details),
            None,
        )
    })?;
    Ok(())
}

/// ADR-0012 item 186 (#388): the tier a write session's confirm runs at. A
/// session in which the drive refused a write with Logical Block Protection
/// armed — in this run or an earlier one, retried and sealed or left
/// `interrupted` — confirms in full, every file read back against the front
/// index, whatever the caller asked (`--full-confirm` or not): the drive
/// reports a refusal late, so a file before the one being written can be
/// incomplete, and when its position could not be read nothing marks that
/// file. The refusal is read from the volume's events
/// ([`crate::db::events::lbp_refusal_seen`]), so a `volume resume` in another
/// process upgrades as the run that saw it does. Says why, once, when it
/// upgrades; otherwise `asked` stands and nothing is said.
fn tier_after_lbp_refusals(conn: &Connection, volume_id: i64, asked: Tier) -> Result<Tier> {
    if asked == Tier::Integrity || !crate::db::events::lbp_refusal_seen(conn, volume_id)? {
        return Ok(asked);
    }
    crate::progress::say(
        "the drive refused a write with Logical Block Protection armed in this session: the \
         confirm reads every file back (ADR-0012 item 186)",
    );
    Ok(Tier::Integrity)
}

/// Item 174's re-send: the Layout's content entries at positions `from` to
/// `until - 1`, each through the verified write pipeline from its staged
/// file, its slice's catalog position recorded `written` again with the hash
/// of the bytes the store took. Before a retried seal it is the run's one
/// retry; on a resume after a recorded warning it writes again what a
/// refusal left not whole (#531).
///
/// A refusal under Logical Block Protection is recorded on `volume_id`
/// first ([`record_lbp_refusal`], ADR-0012 item 186; `retry_due` is whether
/// the run's one retry is still unspent), then every position from the file
/// the drive's position is in (or from `from`, when the store cannot tell)
/// goes back to `pending` — st and the drive write behind, so a refusal
/// surfacing here may be of a block of a file this re-send already recorded
/// `written` (#531) — and it is returned as `Ok(Some((file, error)))`, the
/// file being the one whose write returned it. Any other failure (a staged
/// file that cannot be read, a hash that no longer matches) is an error; a
/// hash that no longer matches names its slice and marks it as the first
/// send's L2 abort does ([`abort_reason`], W3, ADR-0012 item 347
/// Q18). Either way the session is left resumable and the file it stopped in
/// stays `pending`.
#[allow(clippy::too_many_arguments)]
fn resend_entries(
    conn: &Connection,
    store: &mut dyn Store,
    layout: &Layout,
    volume_id: i64,
    write_ids: &[(i64, i64)],
    from: u32,
    until: u32,
    retry_due: bool,
) -> Result<Option<(u32, TapectlError)>> {
    let mut pool =
        BufferPool::with_queue_bytes(layout.block_size.max(1) as usize, pipeline::QUEUE_BYTES);
    let mut entries: Vec<&LayoutEntry> = layout
        .entries
        .iter()
        .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
        .filter(|e| (from..until).contains(&(e.position as u32)))
        .collect();
    entries.sort_by_key(|e| e.position);
    for entry in entries {
        let path = entry_path(entry)?;
        let size = entry.size_bytes.ok_or_else(|| {
            TapectlError::Other(format!(
                "entry at position {} has no recorded size",
                entry.position
            ))
        })?;
        let expected = entry.sha256.as_deref();
        let file = crate::util::DropBehind::open(path).map_err(|e| {
            TapectlError::SourceIo(format!("open entry at position {}: {e}", entry.position))
        })?;
        let streamed = pipeline::write_verified(&mut pool, file, size, expected, |src| {
            store.execute(&mut crate::progress::CountingReader(src), size, false)
        });
        let actual = match streamed.verdict(expected) {
            Verdict::Written(actual) => actual,
            // W3 (ADR-0012 item 347 Q18): named and marked as the first
            // send's L2 abort is, with what comes next after a re-send
            // (item 347 Q14): not the resume, which refuses the marked
            // slice (item 349 Q38) and sends each slice from the catalog's
            // path where `volume read-slices` put one, else from the path
            // the session froze (item 350 Q44).
            Verdict::Mismatch(actual) => {
                return Err(resend_mismatch(
                    conn,
                    &layout.label,
                    entry,
                    path,
                    expected,
                    &actual,
                ))
            }
            Verdict::Failed(e @ TapectlError::LbpRefusal(_)) => {
                let at = entry.position as u32;
                record_lbp_refusal(conn, volume_id, &layout.label, at, retry_due)?;
                let not_whole = locate_refused_file(store, layout, from, at).unwrap_or(from);
                demote_positions_from(conn, write_ids, not_whole as usize)?;
                return Ok(Some((at, e)));
            }
            Verdict::Failed(e) => return Err(e),
        };
        crate::progress::log(&format!(
            "wrote file {} ({}) again after the refusal",
            entry.position,
            entry.kind.type_label()
        ));
        if let ZoneKind::Slice { stage_slice_id } = entry.kind {
            for (write_id, _) in write_ids {
                busy::retry(BusyPolicy::DEFAULT, "a slice's write position", || {
                    Ok(conn.execute(
                        "UPDATE write_positions
                         SET status = 'written', written_at = datetime('now'),
                             sha256_on_volume = ?1
                         WHERE write_id = ?2 AND stage_slice_id = ?3",
                        params![actual, write_id, stage_slice_id],
                    )?)
                })?;
            }
        }
    }
    Ok(None)
}

/// Record what a run's store decided about Logical Block Protection on the
/// volume its session writes (#388, migration 041; ADR-0012 items 161,
/// 165), merged with the session's earlier runs: the first run's word
/// stands while every later run agrees, and any disagreement is `mixed`.
/// `write_lbp_note` says why LBP did not run (`off`), or that a run lacked
/// it (`mixed`). A change writes a `write_lbp` event. Idempotent: the same
/// store recorded twice changes nothing. [`Protection::NotApplicable`] — a
/// test double, variable-block mode — records nothing.
///
/// `earlier_run_wrote`: files an earlier run of this session wrote are on
/// the tape before this run's. With no record on the volume, that run
/// predates tapectl 1.7.2, which never armed LBP, so a run with LBP now
/// makes the session `mixed`, never `on` ([`merge_write_lbp`]).
pub fn record_run_protection(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    protection: &Protection,
    earlier_run_wrote: bool,
) -> Result<()> {
    let (word, reason) = match protection {
        Protection::Lbp { .. } => ("on", None),
        Protection::Unavailable(reason) => ("off", Some(reason.as_str())),
        Protection::NotApplicable => return Ok(()),
    };
    busy::retry(BusyPolicy::DEFAULT, "the volume's write check", || {
        let tx = busy::immediate_tx(conn)?;
        let (was, was_note): (Option<String>, Option<String>) = tx.query_row(
            "SELECT write_lbp, write_lbp_note FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (now, note) = merge_write_lbp(
            was.as_deref(),
            was_note.as_deref(),
            word,
            reason,
            earlier_run_wrote,
        );
        if was.as_deref() != Some(now) || was_note != note {
            tx.execute(
                "UPDATE volumes SET write_lbp = ?2, write_lbp_note = ?3 WHERE id = ?1",
                params![volume_id, now, note],
            )?;
            crate::db::events::log_event(
                &tx,
                "volume",
                volume_id,
                Some(label),
                "write_lbp",
                Some("write_lbp"),
                was.as_deref(),
                Some(now),
                note.as_deref(),
                None,
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// The merge [`record_run_protection`] makes: `(write_lbp, write_lbp_note)`
/// from what the volume holds and this run's word and reason.
///
/// No record (`was` NULL) while an earlier run of the session wrote
/// (`earlier_run_wrote`) is a run by a tapectl before 1.7.2: it wrote
/// without LBP, so this run's `on` merges to `mixed`, and its `off` stays
/// `off` (no run had it). No record and nothing written before is this
/// run's word alone.
fn merge_write_lbp(
    was: Option<&str>,
    was_note: Option<&str>,
    word: &'static str,
    reason: Option<&str>,
    earlier_run_wrote: bool,
) -> (&'static str, Option<String>) {
    match (was, word) {
        (None, "on") if earlier_run_wrote => ("mixed", Some(EARLIER_RUN_UNRECORDED.to_string())),
        (None, _) => (word, reason.map(str::to_string)),
        (Some("on"), "on") => ("on", None),
        (Some("off"), "off") => ("off", reason.or(was_note).map(str::to_string)),
        (_, "off") => (
            "mixed",
            Some(format!(
                "a run of this session wrote without it: {}",
                reason.unwrap_or("no reason given")
            )),
        ),
        (Some("off"), _) => (
            "mixed",
            Some(format!(
                "an earlier run of this session wrote without it: {}",
                was_note.unwrap_or("no reason given")
            )),
        ),
        (_, _) => ("mixed", was_note.map(str::to_string)),
    }
}

/// [`merge_write_lbp`]'s note for a session an earlier run of which wrote
/// with no record of the check: a tapectl before 1.7.2.
const EARLIER_RUN_UNRECORDED: &str =
    "an earlier run of this session wrote without it: it ran before tapectl 1.7.2";

/// Item 175's fallback read policy, before a write session's confirm: arm
/// LBP_R for it when every run of the session wrote with LBP
/// (`volumes.write_lbp = 'on'`), so the readback never asks the drive for a
/// CRC of a block written without one. Under [`LbpReadPolicy::AllReads`]
/// (item 162) every open armed LBP_R already, and this asks nothing. Returns
/// whether it armed the read check.
pub fn arm_read_check_for_confirm(
    conn: &Connection,
    store: &mut dyn Store,
    volume_id: i64,
    policy: LbpReadPolicy,
) -> Result<bool> {
    if policy != LbpReadPolicy::OnlyConfirmOfLbpWrite {
        return Ok(false);
    }
    let write_lbp: Option<String> = conn.query_row(
        "SELECT write_lbp FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    if write_lbp.as_deref() != Some("on") {
        crate::progress::log(
            "Logical Block Protection: the confirm reads without the read check — not every \
             block of this session was written with LBP",
        );
        return Ok(false);
    }
    store.arm_read_check()
}

/// The seal marker is on tape; confirm has not run yet. Its only operation
/// is [`Self::confirm`].
pub struct SealedPending {
    built: BuiltLayout,
    volume_id: i64,
    write_ids: Vec<(i64, i64)>,
    /// Where confirm reads the seal marker (issue #397): last when this
    /// session has just written or just read it, first otherwise.
    seal_order: ReadOrder,
    /// The seal marker's on-tape bytes, when this contact already read them
    /// (a resume's contact check, issue #403) — `confirm` starts from them
    /// instead of locating the seal a second time. `None` after `seal()`.
    seal_bytes: Option<Vec<u8>>,
    /// How the tape ended: the seal is at M (full) or K+1 (short).
    ending: Ending,
    /// The early warning came in a data slice: the readback past it is owed
    /// under every tier (§5.2 W9, ADR-0012 item 114).
    warning_in_data: bool,
}

impl SealedPending {
    /// How the tape ended: what `write::finish_session` records as
    /// `volumes.ended_after` beside `sealed_at` when `seal()` returns
    /// ([`Ending::recorded_ended_after`]; `layout-session.md`: "written in
    /// the same transaction as `sealed_at`").
    pub fn ending(&self) -> Ending {
        self.ending
    }

    /// Whether the drive's early warning came in a data slice of this
    /// session (§5.2 W4's first two cases), so its confirm owes the readback
    /// of the entry at `ended_after` and the seal under every tier (§5.2 W9,
    /// ADR-0012 item 114). Test-only (item 347 A9): `confirm` reads the
    /// field itself.
    #[cfg(test)]
    pub fn readback_past_warning(&self) -> bool {
        self.warning_in_data
    }

    /// `SealedPending -> ConfirmOutcome`. Runs `store.confirm` (the §5 chain
    /// walk), records a `verification_sessions` row (`verify_type`:
    /// Integrity -> 'full', Navigable -> 'quick', ADR-0001), then three
    /// outcomes, not two (ADR-0012's 2026-09-18 amendment, issues
    /// #260/#267): pass => ONE transaction flipping `writes` 'completed'
    /// ('range' when some, not all, of its set is here, #478 and ADR-0012
    /// item 288; a set none of which is on the tape, planned and not written,
    /// has no row after it),
    /// `snapshots` 'current' (a range's only by ADR-0012 item 128),
    /// `volumes` 'sealed'; a mismatch that
    /// `Evidence::proves_medium_bad` => `volumes.observed_condition`
    /// 'quarantined', `writes` 'aborted'; a mismatch that does NOT => nothing
    /// touched on `volumes`, `writes` 'interrupted' so `volume resume` can
    /// re-enter this same method (staging kept in every case — this method
    /// never touches staging).
    ///
    /// `tier` is the caller's ask, raised to [`Tier::Integrity`] when the
    /// drive refused a write of this session with Logical Block Protection
    /// armed, in any run (ADR-0012 item 186, [`tier_after_lbp_refusals`]).
    ///
    /// This form has no `Config`, so a continued full readback is bounded by
    /// the archive sets' `verify_interval_days` alone. Every production path
    /// (`volume write`, `volume resume`) goes through
    /// [`Self::confirm_under_default_interval`] instead.
    pub fn confirm(
        self,
        conn: &Connection,
        store: &mut dyn Store,
        tier: Tier,
    ) -> Result<ConfirmOutcome> {
        self.confirm_under_default_interval(conn, store, tier, None)
    }

    /// [`Self::confirm`] with `[defaults] verify_interval_days` for the
    /// readback age gate (issue #453): the interval of every unit whose
    /// archive set names none, so a home that sets it only in `[defaults]`
    /// does not continue a readback its own policy calls overdue.
    pub fn confirm_under_default_interval(
        self,
        conn: &Connection,
        store: &mut dyn Store,
        tier: Tier,
        default_verify_interval_days: Option<i64>,
    ) -> Result<ConfirmOutcome> {
        // ADR-0012 item 186 (#388): a session the drive refused a write in,
        // with Logical Block Protection armed, confirms in full whatever was
        // asked. Decided before anything below reads the tier, so a full
        // readback an interruption stopped is continued (#410) as any other.
        let tier = tier_after_lbp_refusals(conn, self.volume_id, tier)?;
        let verify_type = tier.verify_type();
        // Issue #410: read before this confirm's own row exists, which
        // would otherwise be "the latest" itself.
        let resume = match tier {
            Tier::Integrity => {
                interrupted_readback(conn, self.volume_id, default_verify_interval_days)?
            }
            Tier::Navigable => None,
        };
        if let Some(r) = &resume {
            tracing::info!(
                label = %self.built.layout.label,
                files = r.checkpoints.passed.len(),
                "continuing an interrupted full readback: files it read back clean are not \
                 read again if the front index is unchanged"
            );
        }
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, ?2, 'in_progress')",
            params![self.volume_id, verify_type],
        )?;
        let vs_id = conn.last_insert_rowid();

        // Issue #376 (c): the status each `writes` row entered confirm in —
        // `in_progress` after a fresh seal, `interrupted` on a re-confirm,
        // `aborted` for a session `adopt_aborted` picked up (#280). The seal
        // transaction below completes a row only if it still reads the same,
        // so an abort that landed during the readback is reported, never
        // overwritten.
        let entry_statuses: Vec<String> = self
            .write_ids
            .iter()
            .map(|(write_id, _)| {
                conn.query_row(
                    "SELECT status FROM writes WHERE id = ?1",
                    params![write_id],
                    |r| r.get(0),
                )
            })
            .collect::<rusqlite::Result<_>>()?;

        // Issue #386: the readback — hours on a full cartridge — is its own
        // phase, counted byte by byte through `Store::confirm`. A quick
        // confirm reads no content file, so only a full one has a byte
        // total (as `volume verify` already does).
        let total = match tier {
            Tier::Integrity => {
                super::write::readback_bytes(&self.built.layout, self.ending.recorded_ended_after())
            }
            Tier::Navigable => None,
        };
        let phase = crate::progress::phase("confirm", total);
        // Issue #410: every file read back clean is recorded as the walk
        // goes, so an interruption (#404) leaves this readback continuable.
        // Best-effort: a row that cannot be written costs one re-read on a
        // later resume, never this readback.
        let record = |c: Checkpoint<'_>| record_checkpoint(conn, vs_id, resume.as_ref(), c);
        let plan = ConfirmPlan::new(tier)
            .with_order(self.seal_order)
            .resuming(Continuation::checkpoints(resume.as_ref()));
        let plan = match tier {
            Tier::Integrity => plan.checkpointing(&record),
            Tier::Navigable => plan,
        };
        // #420: the walk reads the seal at K+1 on a short ending and nothing
        // after K (§5.1, §6), and after a warning in a data slice it reads
        // back the entry at `ended_after` (K, or M-1 when the warning came in
        // the last slice) under every tier (§5.2 W9, ADR-0012 item 114).
        let ended_after = self.ending.recorded_ended_after();
        let readback = if self.warning_in_data {
            match ended_after {
                Some(k) => Some(k),
                None => Some(planned_seal_position(&self.built.layout)? - 1),
            }
        } else {
            None
        };
        let plan = plan
            .with_seal(self.seal_bytes.as_deref())
            .with_ending(ended_after)
            .reading_back(readback);
        let evidence = store.confirm_with(&self.built.layout, plan)?;
        phase.done();
        let passed = evidence.mismatches.is_empty();
        // ADR-0012's 2026-09-18 amendment: a mismatch alone is not a
        // quarantine verdict. A full confirm (`--full-confirm`) reads back
        // the WHOLE cartridge — hours on a full LTO-6 — and one transient
        // SCSI error in that window must not condemn a physically sound
        // tape.
        let proves_medium_bad = evidence.proves_medium_bad();

        // Issue #377: recorded after an hours-long readback, so a busy
        // catalog is waited out rather than failing the confirm.
        busy::retry(
            BusyPolicy::DEFAULT,
            "the confirm's verification session",
            || {
                Ok(conn.execute(
                    &format!(
                        "UPDATE verification_sessions
                 SET completed_at = datetime('now'), outcome = ?1,
                     slices_checked = ?2, slices_passed = ?3, slices_failed = ?4,
                     {STARTED_AT_FROM_CHECKPOINTS}
                 WHERE id = ?5"
                    ),
                    // Review 15 #44: tape files, as the walk counted
                    // them, the same figures `volume verify` records.
                    params![
                        if passed { "passed" } else { "failed" },
                        evidence.files_checked as i64,
                        evidence.files_passed as i64,
                        super::verify::failed_files(&evidence) as i64,
                        vs_id,
                    ],
                )?)
            },
        )?;
        // Issue #142: the same per-mismatch detail `volume verify` records,
        // through the same writer — write-time confirm is the OTHER producer
        // of an `Evidence`, and a quarantine that cannot say which position
        // failed is as unhelpful here as it was there.
        super::verify::record_verification_results(conn, vs_id, self.volume_id, &evidence)?;

        if passed {
            // IMMEDIATE (issue #377: it reads snapshot statuses, then
            // writes) and retried as a whole on a busy catalog — a dropped
            // transaction rolls back, so each attempt starts clean.
            // The last position a split counts: K on a short seal, M-1 on a
            // full one (`layout-session.md`, "A write that may span").
            let counted_through = match self.ending {
                Ending::Short { ended_after } => ended_after,
                Ending::Full => planned_seal_position(&self.built.layout)?.saturating_sub(1),
            };
            let (promoted, unwritten_units, range_units) =
                busy::retry(BusyPolicy::DEFAULT, "the seal", || {
                    let tx = busy::immediate_tx(conn)?;
                    // #478 and ADR-0012 items 121 and 288 (`layout-session.md`,
                    // "Confirm of a short ending"): every row of the session
                    // splits three ways, on either ending ([`span_split`]):
                    // `completed` when the whole set is here, `range` when some
                    // of it is, and when none is, the row and its positions are
                    // deleted: the plan listed the set and the seal withdrew
                    // it. `range` is written here and nowhere else.
                    let unit_name = |snapshot_id: i64| -> Result<String> {
                        Ok(tx
                            .query_row(
                                "SELECT u.name FROM snapshots s JOIN units u ON u.id = s.unit_id
                             WHERE s.id = ?1",
                                params![snapshot_id],
                                |r| r.get(0),
                            )
                            .optional()?
                            .unwrap_or_else(|| format!("snapshot {snapshot_id}")))
                    };
                    let mut whole_snapshots: Vec<i64> = Vec::with_capacity(self.write_ids.len());
                    let mut unwritten_units: Vec<String> = Vec::new();
                    let mut range_units: Vec<RangeUnit> = Vec::new();
                    let mut range_writes: Vec<(i64, i64)> = Vec::new();
                    for ((write_id, snapshot_id), entered) in
                        self.write_ids.iter().zip(&entry_statuses)
                    {
                        let split = span_split(&tx, *write_id, counted_through)?;
                        // ADR-0012 2026-10-06 item 24: `write_verified` means
                        // fully read back — an Integrity confirm, never a quick one.
                        // A range is terminal like a completed write (item 121),
                        // and `volume verify` marks one read back in full as it
                        // marks a completed one (item 127), so it is recorded the
                        // same way.
                        let completed = match split {
                        Split::Completed => tx.execute(
                            "UPDATE writes SET status = 'completed', completed_at = datetime('now'),
                                    write_verified = ?3
                             WHERE id = ?1 AND status = ?2",
                            params![write_id, entered, tier == Tier::Integrity],
                        )?,
                        Split::Range { .. } => {
                            // The range is the row's `written` positions
                            // (item 121), and its stretch is read from them
                            // (`coverage::index_versions_for_ranges`): a position past
                            // the tape's end is `pending`, never `written`.
                            tx.execute(
                                "UPDATE write_positions
                                 SET status = 'pending', written_at = NULL, sha256_on_volume = NULL
                                 WHERE write_id = ?1 AND status = 'written'
                                   AND CAST(position AS INTEGER) > ?2",
                                params![write_id, counted_through],
                            )?;
                            tx.execute(
                                "UPDATE writes SET status = 'range', completed_at = datetime('now'),
                                        write_verified = ?3
                                 WHERE id = ?1 AND status = ?2",
                                params![write_id, entered, tier == Tier::Integrity],
                            )?
                        }
                        Split::Unwritten => {
                            // Nothing of the set counts on this tape: the row
                            // and its positions go, and the set's slices stay
                            // staged for the next write (item 288).
                            let row = tx.query_row(
                                "SELECT status FROM writes WHERE id = ?1",
                                params![write_id],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()?;
                            if row.as_deref() == Some(entered.as_str()) {
                                tx.execute(
                                    "DELETE FROM write_positions WHERE write_id = ?1",
                                    params![write_id],
                                )?;
                                tx.execute("DELETE FROM writes WHERE id = ?1", params![write_id])?
                            } else {
                                0
                            }
                        }
                    };
                        if completed > 0 {
                            match split {
                                Split::Completed => whole_snapshots.push(*snapshot_id),
                                Split::Range {
                                    first_slice,
                                    last_slice,
                                } => {
                                    range_units.push(RangeUnit {
                                        unit: unit_name(*snapshot_id)?,
                                        first_slice,
                                        last_slice,
                                    });
                                    range_writes.push((*write_id, *snapshot_id));
                                }
                                Split::Unwritten => unwritten_units.push(unit_name(*snapshot_id)?),
                            }
                        }
                        if completed == 0 {
                            // Issue #376 (c): the row moved while confirm read the
                            // tape — an operator's abort got there first. Dropping
                            // `tx` rolls back; nothing is sealed over it.
                            let now: Option<String> = tx
                                .query_row(
                                    "SELECT status FROM writes WHERE id = ?1",
                                    params![write_id],
                                    |r| r.get(0),
                                )
                                .ok();
                            return Err(TapectlError::Other(format!(
                                "volume \"{}\": the confirm readback passed, but write session \
                             {write_id} changed while it ran (entered confirm `{entered}`, now \
                             `{}`) — most likely `tapectl volume abort`. The catalog was NOT \
                             updated to sealed over it: the volume stays `initialized` and \
                             does not count as a copy. The tape itself is sealed; see `tapectl \
                             volume resume` for re-confirming an aborted session.",
                                self.built.layout.label,
                                now.as_deref().unwrap_or("gone"),
                            )));
                        }
                    }
                    // Item 128 (`layout-session.md`, "Promotion and the retire
                    // floor"): a range promotes its version once every slice of
                    // its stage set is on a sealed volume, this one counted (it
                    // is still `initialized` here, so it is named). A version
                    // spread over several tapes is promoted at the last one's
                    // seal, whichever order they were written in.
                    for (write_id, snapshot_id) in &range_writes {
                        let everywhere: bool = tx.query_row(
                            &format!(
                                "SELECT {} FROM writes w WHERE w.id = ?1",
                                crate::policy::coverage::every_slice_on_sealed_volume_sql(
                                    "w.stage_set_id",
                                    Some("?2"),
                                )
                            ),
                            params![write_id, self.volume_id],
                            |r| r.get(0),
                        )?;
                        if everywhere {
                            whole_snapshots.push(*snapshot_id);
                        }
                    }
                    // Snapshot promotions, plus what each one needs for its audit
                    // row (issue #58; `promote_sealed_snapshots`).
                    // Only a set this tape holds whole, or a range that makes its
                    // set whole on sealed volumes, promotes its snapshot: a set
                    // not written has no copy yet (#420).
                    let promoted = promote_sealed_snapshots(&tx, &whole_snapshots)?;
                    // Issue #461: the same guard `adopt_lost` puts on this
                    // UPDATE. A write session's volume is `initialized` from
                    // `volume init` to this line (`is_write_target`), and a
                    // `volume retire` or `cartridge retire` that landed during
                    // an hours-long readback has moved it. Unguarded, this
                    // statement set the retired volume back to `sealed`, and
                    // it counted as a copy again. The `sealed_at IS NULL`
                    // clause `adopt_lost` also has is NOT here: the seal is
                    // already recorded on the row by the time confirm runs
                    // (issue #330).
                    // #420: `ended_after` is K on a short seal, NULL on a full
                    // one (migration 038), confirmed by this readback.
                    let sealed = tx.execute(
                        "UPDATE volumes SET status = 'sealed', ended_after = ?2
                     WHERE id = ?1 AND status = 'initialized'",
                        params![self.volume_id, self.ending.recorded_ended_after()],
                    )?;
                    if sealed == 0 {
                        // As for the `writes` guard above: dropping `tx` rolls
                        // back the completed `writes` rows and the snapshot
                        // promotions; nothing is recorded over the change.
                        let now: Option<String> = tx
                            .query_row(
                                "SELECT status FROM volumes WHERE id = ?1",
                                params![self.volume_id],
                                |r| r.get(0),
                            )
                            .ok();
                        return Err(TapectlError::Other(format!(
                            "volume \"{}\": the confirm readback passed, but the volume changed \
                         while it ran (it was `initialized` when the session began, now `{}`) — \
                         most likely `tapectl volume retire` or `cartridge retire`. The catalog \
                         was NOT updated to sealed over it: the volume keeps the status it was \
                         given and does not count as a copy. The tape itself is sealed.",
                            self.built.layout.label,
                            now.as_deref().unwrap_or("gone"),
                        )));
                    }
                    tx.commit()?;
                    Ok((promoted, unwritten_units, range_units))
                })?;

            // Audit rows are emitted AFTER the commit, deliberately, and a
            // failure here is warned about rather than propagated (issue #58).
            //
            // Inside the transaction, a failing audit insert would roll back
            // the seal — leaving a tape that is physically sealed (the seal
            // marker is already on it; `seal` ran before `confirm`) while the
            // catalog still calls the volume unsealed. That is a divergence
            // ADR-0001 would quarantine on at next contact, traded for an
            // advisory row. The audit trail is advisory; the seal record is
            // not. Losing an event is strictly the cheaper failure, so the
            // ordering is chosen rather than incidental.
            log_sealed_promotions(conn, promoted, "sealed successfully");
            let sealed = SealedSession {
                volume_id: self.volume_id,
                label: self.built.layout.label.clone(),
                ending: self.ending,
                unwritten_units,
                range_units,
            };
            if let Some(report) = sealed.short_ending_report() {
                // Once in the session log (#388): an INFO event is teed there
                // too. `volume write` prints it on stderr.
                crate::progress::log(&report);
            }
            Ok(ConfirmOutcome::Sealed(sealed))
        } else if proves_medium_bad {
            // Issue #242: the chain-walk's own quarantine finding is an
            // observed fact too -- `observed_condition`, not `status`. This
            // volume never reached the transaction above, so `status` is
            // left exactly where it was (never 'sealed'). `aborted` here is
            // not final: the seal is recorded, so once a clean full verify
            // clears the condition `volume resume` adopts this session
            // (`InterruptedSession::adopt_aborted`, ADR-0012 2026-09-23).
            Ok(ConfirmOutcome::Quarantined(record_quarantine(
                conn,
                self.volume_id,
                &self.built.layout.label,
                &self.write_ids,
                QuarantineReason::ConfirmFailed(evidence),
            )?))
        } else {
            // ADR-0012's 2026-09-18 amendment (issues #260/#267): nothing
            // here proves the medium bad, so nothing is asserted about it
            // either way -- `observed_condition` is left exactly as it was
            // (and `status` was never touched by this branch to begin
            // with). `writes` rows move to `interrupted`, NOT `aborted`:
            // confirm is idempotent and the tape is physically unchanged by
            // a failed read, so `tapectl volume resume` must be able to
            // pick this session back up (`rehydrate` selects only
            // `interrupted` rows) and re-enter confirm.
            mark_writes(conn, &self.write_ids, "interrupted")?;
            Ok(ConfirmOutcome::Inconclusive(InconclusiveSession {
                volume_id: self.volume_id,
                label: self.built.layout.label.clone(),
                evidence,
            }))
        }
    }

    /// Move this session's `writes` rows to `'interrupted'` without ever
    /// calling `confirm` (issue #276's `TAPECTL_TEST_PAUSE_AFTER_SEAL` hook,
    /// `volume::write::finish_session`). Exposed `pub(crate)` rather than
    /// inlined at that call site because `write_ids` and [`mark_writes`] are
    /// both private to this module; this is a thin, read-only-in-intent
    /// door onto the same helper `confirm`'s own `Inconclusive`/`Quarantined`
    /// arms use, so an interruption caught here leaves EXACTLY the same
    /// `writes.status = 'interrupted'` / `volumes.sealed_at` set /
    /// `volumes.status = 'initialized'` shape migration 018's case (b)
    /// describes — `tapectl volume resume` (`rehydrate` selects
    /// `interrupted` rows, `seal_recorded` reads `sealed_at`) picks it back
    /// up and re-enters confirm directly, exactly as it does for a real
    /// `Inconclusive` outcome.
    pub(crate) fn mark_interrupted(&self, conn: &Connection) -> Result<()> {
        mark_writes(conn, &self.write_ids, "interrupted")
    }
}

/// What a session whose frozen staging files are gone can still be, for
/// [`InterruptedSession::load`]'s refusals (W13, ADR-0012 item 347): an
/// `interrupted` one is abandoned by `volume abort`, whose own texts name
/// the way on (a write of the volume again, or none when its seal is
/// recorded: #280, ADR-0003); an adopted `aborted` one, which `volume abort`
/// refuses, cannot be re-confirmed.
fn without_frozen_files(label: &str, status: &str) -> String {
    if status == "aborted" {
        "this aborted session cannot be re-confirmed; copy its data to another volume if it \
         must count as a copy."
            .to_string()
    } else {
        format!("this session cannot be resumed, only abandoned: `tapectl volume abort {label}`.")
    }
}

// ── shared execute loop ──

/// The ONE place the park hook's environment variable is read (issue #113).
///
/// Deliberately a boundary function rather than a lookup inside `run_entries`:
/// environment variables are process-global, so an in-process test that set
/// one would leak into every other test running in parallel in the same
/// binary — reintroducing exactly the nondeterminism #113 exists to remove.
/// With the marker passed in as a parameter, the hook is testable by passing
/// `Some(path)` and no test ever touches the environment.
fn park_marker_from_env() -> Option<String> {
    crate::test_hook::read("TAPECTL_TEST_PAUSE_AFTER_PLAN")
        .map(|v| v.to_string_lossy().into_owned())
}

/// The shared per-entry execute loop (§9's `execute`): both a fresh
/// `PlannedSession::execute` (`start_index = 0`) and a resumed
/// `InterruptedSession::resume` (`start_index` from the two-case cursor
/// rule) funnel through this, so there is exactly one implementation of
/// "stream an entry, update its cursor row." Never includes the seal marker
/// entry — that is `ReadyToSeal::seal`'s job alone (sacred invariant 1).
///
/// Tri-layer L2 hash verification aborts cleanly on a mismatch; a
/// `store.execute` error is caught, never a hard `Err` out of the whole
/// session — a full medium is the same clean abort, any other failure an
/// `interrupted` session (issue #408); `is_interrupted` is asked before each
/// entry and while parked.
//
// Ten parameters, over clippy's threshold. Grouping them into a struct
// would be churn for its own sake: this is a private function with exactly
// two call sites, and every argument is already a distinct piece of session
// state that the typestate deliberately keeps separate. Same allow the audit
// trail's `log_event` carries for the same reason.
#[allow(clippy::too_many_arguments)]
fn run_entries(
    conn: &Connection,
    store: &mut dyn Store,
    built: BuiltLayout,
    volume_id: i64,
    write_ids: Vec<(i64, i64)>,
    slice_write_id: HashMap<i64, i64>,
    start_index: usize,
    is_interrupted: &mut dyn FnMut() -> bool,
    park_marker: Option<String>,
    post_warning_bytes: Option<u64>,
) -> Result<ExecuteOutcome> {
    let content_entries: Vec<&LayoutEntry> = built
        .layout
        .entries
        .iter()
        .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
        .collect();
    // #420: the planned seal position M, and the on-tape bytes before the
    // first entry this call writes — the store counts its early warning's
    // `bytes_at` from its own open, and the event counts from BOT.
    let planned_seal = planned_seal_position(&built.layout)?;
    let block_size = built.layout.block_size.max(1);
    let bytes_before_this_call: u64 = content_entries[..start_index]
        .iter()
        .map(|e| e.on_tape_bytes(block_size).unwrap_or(0))
        .sum();

    // Issue #113: the beginning-of-tape resume arm of the mhvtl gate used to
    // race. It waited on `writes.status='in_progress'` — true from `plan()`,
    // BEFORE any entry is confirmed — and then signalled, so the writer could
    // confirm entry 0 inside the signal-delivery window and break the arm's
    // "zero confirmed" assertion. It reds roughly 1 run in 3.
    //
    // That is structural, not tuning: "in_progress with zero confirmed" is a
    // MOMENT, not a state a poller can latch onto. Widening the bound to 0..1
    // was rejected — it turns the BOT arm into a duplicate of the midwrite arm
    // and deletes the beginning-of-tape case entirely. So the race is removed
    // at its source: when this variable names a path, execute parks HERE, at
    // exactly the BOT state, and announces it by creating that file. The gate
    // waits for the file (a fact, not a timing guess), then signals.
    //
    // The park loop reuses `is_interrupted` rather than inventing a second
    // mechanism, so the wake-up path is the very code the arm exists to test.
    // Three safety properties, all deliberate:
    //   - unset variable => not one branch taken, zero production behavior
    //     change (this is a runtime check because `#[cfg(test)]` does not
    //     reach integration binaries — the #87 finding);
    //   - it warns LOUDLY, so it can never be doing this silently on a real
    //     tape;
    //   - it TIMES OUT back into the normal write rather than parking
    //     forever, so a gate that never signals fails on its assertion with a
    //     sealed volume instead of hanging the suite.
    if start_index == 0 {
        if let Some(marker) = park_marker {
            tracing::warn!(
                marker = %marker,
                "TAPECTL_TEST_PAUSE_AFTER_PLAN is set — parking after plan() with no \
                 entry written, waiting to be interrupted. This is a TEST hook; it must \
                 never be set for a real write."
            );
            std::fs::write(&marker, "parked\n").map_err(|e| {
                TapectlError::Other(format!(
                    "TAPECTL_TEST_PAUSE_AFTER_PLAN: cannot create readiness marker {marker}: {e}"
                ))
            })?;

            let parked_at = std::time::Instant::now();
            let limit = std::time::Duration::from_secs(120);
            while !is_interrupted() {
                if parked_at.elapsed() >= limit {
                    tracing::warn!(
                        "TAPECTL_TEST_PAUSE_AFTER_PLAN: no interrupt within 120s — \
                         proceeding with a normal write so the caller fails on its own \
                         assertion rather than hanging"
                    );
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if is_interrupted() {
                mark_writes(conn, &write_ids, "interrupted")?;
                return Ok(ExecuteOutcome::Interrupted(InterruptedSession {
                    built,
                    volume_id,
                    write_ids,
                    slice_write_id,
                    adopted_from_aborted: false,
                    reason: None,
                    recorded: RecordedEnding::default(),
                    post_warning_bytes,
                }));
            }
        }
    }

    // Issue #386: the write phase — every byte streamed to the store is
    // counted, and the file being written is the current item. A resume
    // counts only what is left to write.
    let mut to_write: u64 = content_entries[start_index..]
        .iter()
        .filter_map(|e| e.size_bytes)
        .sum();
    let file_count = built.layout.entries.len();
    let phase = crate::progress::phase("write", Some(to_write));
    // Issue #390: the write pipeline's buffers, one tape block each, reused
    // by every entry of this call; their total is the pipeline's memory
    // bound (`pipeline::QUEUE_BYTES`).
    let mut pool = BufferPool::with_queue_bytes(
        built.layout.block_size.max(1) as usize,
        pipeline::QUEUE_BYTES,
    );
    // Issue #488 (the write-shaping note's §9 item 3): when the previous
    // file's pipeline returned, for the gap to this file's first block.
    let mut last_file_returned: Option<std::time::Instant> = None;
    // Issue #488: in a `research` build, `TAPECTL_EXP_CROSSFILE=1` carries
    // the write queue across the files this call writes: one reader and one
    // hasher for all of them (`pipeline::crossfile`), each `write_verified`
    // below taking its file from that one queue. No other build has this
    // statement, and with the knob unset it does nothing.
    #[cfg(feature = "research")]
    pool.carry_across(
        content_entries[start_index..]
            .iter()
            .map(|e| {
                Some((
                    entry_path(e).ok()?.to_path_buf(),
                    e.size_bytes?,
                    e.sha256.clone(),
                ))
            })
            .collect(),
    );

    // #388, ADR-0012 item 174: one retry per run after a write the drive
    // refused with Logical Block Protection armed. `resending` holds, while
    // the retry re-sends the files before the one the refusal surfaced in,
    // that file's index and the early warning the store held then.
    let run_first_position = content_entries
        .get(start_index)
        .map_or(planned_seal, |e| e.position as u32);
    let mut retried = false;
    let mut resending: Option<(usize, Option<EarlyWarning>)> = None;
    let mut protection_recorded = false;
    let mut index = start_index;
    while let Some(&entry) = content_entries.get(index) {
        phase.item(format!(
            "file {} of {file_count} ({})",
            entry.position,
            entry.kind.type_label()
        ));
        // Checked BETWEEN entries only — a mid-file kill is a crash, handled
        // by the startup sweep (`crate::db::recover_orphaned_sessions`), not
        // here. Checking before every entry (including the very first of
        // this call) is still "between entries": on a fresh execute there is
        // nothing before entry 0 to interrupt; on a resumed call it is
        // between the previous call's last entry and this one's first.
        if is_interrupted() {
            mark_writes(conn, &write_ids, "interrupted")?;
            return Ok(ExecuteOutcome::Interrupted(InterruptedSession {
                built,
                volume_id,
                write_ids,
                slice_write_id,
                adopted_from_aborted: false,
                reason: None,
                recorded: RecordedEnding::default(),
                post_warning_bytes,
            }));
        }

        let path = entry_path(entry)?;
        // Issue #488: name the staged file to the pipeline trace (its `file`
        // column and its staging-disk columns). Nothing happens unless
        // `TAPECTL_PIPELINE_TRACE=1` started a trace.
        pool.trace_source(path);
        let size = entry.size_bytes.ok_or_else(|| {
            TapectlError::Other(format!(
                "execute: entry at position {} has no recorded size \
                 (validate should have caught this)",
                entry.position
            ))
        })?;

        // Stream the entry into the store through the write pipeline
        // (issue #390): a reader thread reads the staged file, a hasher
        // thread hashes it, and the store's `execute` writes it here, on this
        // thread — three stages overlapped, where they used to take turns.
        // Any store-level failure is caught rather than propagated: a full
        // medium has no salvage path (ADR-0007), so it becomes the same clean
        // abort as a hash mismatch; any other failure — a staged file the
        // disk cannot read, a drive error that is not ENOSPC — becomes an
        // `interrupted` session (issue #408, `Stop` below). Neither is a hard
        // `Err` out of the whole session.
        //
        // Tri-layer L2 (`v2-open-questions.md` §2.4): the hash is of the very
        // bytes the store takes, and a mismatch is a clean abort (ADR-0012
        // item 352 Q51: unless a sealed copy holds the slice, where the
        // session stays interrupted: `first_send_mismatch`). This is what
        // closes the validate->execute TOCTOU window, and since ADR-0012's
        // 2026-09-30 (later) amendment it is also the DEFAULT rot check for
        // staged slices: `validate` only size-checks them unless
        // `--prewrite-hash` asked it to full-hash from disk. Since #390 the
        // verdict comes BEFORE the file's last block is handed to the store:
        // a mismatched file never gets its last block or its filemark, let
        // alone a seal (an empty file, with no block to hold back, is judged
        // after, as every file used to be).
        let entry_started = std::time::Instant::now();
        let expected_hash = entry.sha256.as_deref();
        // Issue #417: read once and not again soon (the next read of a
        // staged slice is the next copy's write), so behind the cursor the
        // pages are dropped instead of filling the host's page cache.
        let (verdict, waits) = match crate::util::DropBehind::open(path) {
            Err(e) => (
                Verdict::Failed(TapectlError::SourceIo(format!(
                    "open entry at position {}: {e}",
                    entry.position
                ))),
                None,
            ),
            Ok(file) => {
                let streamed =
                    pipeline::write_verified(&mut pool, file, size, expected_hash, |src| {
                        // Counted here, as the store takes them — not where
                        // the reader thread, up to a queue ahead, reads them.
                        store.execute(&mut crate::progress::CountingReader(src), size, false)
                    });
                let waits = streamed.stats;
                (streamed.verdict(expected_hash), Some(waits))
            }
        };
        // Issue #488: one clock reading as the file's pipeline returns; the
        // gap to the next file's first block and this slice's position row
        // are measured from it (`finished` below is the other reading).
        let streamed_at = std::time::Instant::now();

        // #388 (migration 041): once per run, after the first entry whose
        // blocks went to the store, what its open decided about Logical
        // Block Protection, merged into the volume's record. A run that
        // wrote nothing records nothing.
        // The files before `start_index` are an earlier run's (a resume
        // that found no slice written starts again from BOT, index 0).
        if !protection_recorded && waits.is_some() {
            record_run_protection(
                conn,
                volume_id,
                &built.layout.label,
                &store.protection(),
                start_index > 0,
            )?;
            protection_recorded = true;
        }

        // Issue #408: only a full medium and a tri-layer L2 mismatch end
        // the session `aborted` — the two ADR-0007 and §2.4 name. Any other
        // failure (a staged file the disk could not read, a drive error that
        // is not ENOSPC) leaves the tape exactly where a crash leaves it: the
        // files before this one whole, this one partial. That is the
        // `interrupted` state resume already repositions from, so the
        // session stays resumable once the cause is fixed.
        let stop = match &verdict {
            Verdict::Written(_) => None,
            Verdict::Mismatch(actual_hash) => Some(first_send_mismatch(
                conn,
                &built.layout.label,
                entry,
                path,
                expected_hash,
                actual_hash,
            )),
            Verdict::Failed(e @ TapectlError::MediumFull(_)) => Some(Stop::Abort(format!(
                "execute failed at position {}: {e}",
                entry.position
            ))),
            // #388, ADR-0012 item 174: a write the drive refused with LBP
            // armed is retried once in this run, from the planned start of
            // the file holding the first block it did not accept; a second
            // leaves the session `interrupted`, as any failed write does.
            Verdict::Failed(e @ TapectlError::LbpRefusal(_)) if !retried => Some(Stop::Retry(
                format!("execute stopped at position {}: {e}", entry.position),
            )),
            Verdict::Failed(e @ TapectlError::LbpRefusal(_)) => {
                Some(Stop::Interrupt(second_refusal(entry.position as u32, e)))
            }
            Verdict::Failed(e) => Some(Stop::Interrupt(format!(
                "execute stopped at position {}: {e}",
                entry.position
            ))),
        };
        // ADR-0012 item 186: a refusal is on the volume the moment the
        // session meets it, before item 174 asks the drive's position,
        // demotes or repositions, so a process killed in any of those still
        // leaves the record that makes the confirm the full one.
        if matches!(verdict, Verdict::Failed(TapectlError::LbpRefusal(_))) {
            record_lbp_refusal(
                conn,
                volume_id,
                &built.layout.label,
                entry.position as u32,
                !retried,
            )?;
        }

        if let ZoneKind::Slice { stage_slice_id } = entry.kind {
            let write_id = *slice_write_id
                .get(&stage_slice_id)
                .expect("plan() populated slice_write_id for every slice entry");
            // Issue #377: the cursor row for a slice already on tape. A busy
            // catalog is waited out (minutes), never allowed to stop the
            // drive mid-tape; each UPDATE is idempotent, so a retry is safe.
            busy::retry(BusyPolicy::DEFAULT, "a slice's write position", || {
                match &verdict {
                    Verdict::Written(actual_hash) => {
                        conn.execute(
                            "UPDATE write_positions
                             SET status = 'written', written_at = datetime('now'),
                                 sha256_on_volume = ?1
                             WHERE write_id = ?2 AND stage_slice_id = ?3",
                            params![actual_hash, write_id, stage_slice_id],
                        )?;
                    }
                    Verdict::Mismatch(_) if matches!(stop, Some(Stop::Interrupt(_))) => {
                        // ADR-0012 item 352 (Q51): a sealed copy holds the
                        // slice, so the session stays resumable and the
                        // position stays owed, as a failed send's does.
                        conn.execute(
                            "UPDATE write_positions SET status = 'pending'
                             WHERE write_id = ?1 AND stage_slice_id = ?2",
                            params![write_id, stage_slice_id],
                        )?;
                    }
                    Verdict::Mismatch(actual_hash) => {
                        // Streamed, but the hash didn't match.
                        conn.execute(
                            "UPDATE write_positions SET status = 'failed', sha256_on_volume = ?1
                             WHERE write_id = ?2 AND stage_slice_id = ?3",
                            params![actual_hash, write_id, stage_slice_id],
                        )?;
                    }
                    Verdict::Failed(_) => {
                        // Never streamed in full (open failed or store.execute
                        // errored) — no sha256_on_volume to record. `failed`
                        // when the session aborts; `pending` when it stays
                        // resumable, since resume writes it again (#408).
                        let status = match &stop {
                            Some(Stop::Interrupt(_) | Stop::Retry(_)) => "pending",
                            _ => "failed",
                        };
                        conn.execute(
                            "UPDATE write_positions SET status = ?1
                             WHERE write_id = ?2 AND stage_slice_id = ?3",
                            params![status, write_id, stage_slice_id],
                        )?;
                    }
                }
                Ok(())
            })?;
        }

        // Issue #386: one session-log line per file written, so a log
        // always says which file a long write was on, and how fast each went.
        // Issue #390 adds where the time went: the tape writer waiting for
        // data (the disk read or the hash behind it), and the reader waiting
        // for queue space (the hash or the tape behind it). Together they
        // name the slowest stage: tape waited ~0 = the drive; both high =
        // the hash; only tape waited high = the staged-file read.
        let finished = std::time::Instant::now();
        let took = finished.duration_since(entry_started);
        // Issue #488 (the write-shaping note's §9 item 3): the time between
        // two files, split. `position row` is this slice's write-position
        // UPDATE, busy waits included; `gap` runs from the previous file's
        // return to this file's first block reaching the store — the
        // previous file's row and log line, the pipeline's restart, this
        // file's first read and hash.
        let position_row = matches!(entry.kind, ZoneKind::Slice { .. })
            .then(|| finished.duration_since(streamed_at));
        let gap = match (last_file_returned, waits.and_then(|w| w.first_block_at)) {
            (Some(previous), Some(first)) => Some(first.saturating_duration_since(previous)),
            _ => None,
        };
        last_file_returned = Some(streamed_at);
        crate::progress::log(&format!(
            "wrote file {} ({}): {} in {}{}{}{}",
            entry.position,
            entry.kind.type_label(),
            crate::progress::format_bytes(size),
            crate::progress::format_duration(took),
            match waits {
                Some(w) => format!(
                    "; tape waited {} for data, queue full {}",
                    crate::progress::format_duration(w.consumer_waited),
                    crate::progress::format_duration(w.producer_waited)
                ),
                None => String::new(),
            },
            between_files(gap, position_row),
            match &stop {
                Some(Stop::Abort(_)) => " — ABORTED",
                Some(Stop::Interrupt(_)) => " — INTERRUPTED",
                Some(Stop::Retry(_)) => " — REFUSED UNDER LBP, RETRYING",
                None => "",
            }
        ));

        match stop {
            None => {}
            Some(Stop::Abort(reason)) => {
                mark_writes(conn, &write_ids, "aborted")?;
                return Ok(ExecuteOutcome::Aborted(AbortedSession {
                    volume_id,
                    reason,
                }));
            }
            Some(Stop::Retry(reason)) => {
                let retry = retry_from_refusal(
                    conn,
                    store,
                    &built.layout,
                    volume_id,
                    &write_ids,
                    run_first_position,
                    entry.position as u32,
                )
                .and_then(|from| {
                    content_entries
                        .iter()
                        .position(|e| e.position as u32 == from)
                        .ok_or_else(|| format!("tape file {from} is not one this session writes"))
                });
                match retry {
                    Ok(from_index) => {
                        // The files it sends again count toward the phase
                        // again.
                        to_write += content_entries[from_index..=index]
                            .iter()
                            .filter_map(|e| e.size_bytes)
                            .sum::<u64>();
                        crate::progress::set_total(to_write);
                        retried = true;
                        resending = Some((index, store.early_warning()));
                        index = from_index;
                        continue;
                    }
                    Err(why) => {
                        let reason = format!(
                            "{} It was not retried: {why}. {CHECK_THE_DRIVE_PATH}",
                            as_sentence(&reason)
                        );
                        crate::progress::log(&reason);
                        mark_writes(conn, &write_ids, "interrupted")?;
                        return Ok(ExecuteOutcome::Interrupted(InterruptedSession {
                            built,
                            volume_id,
                            write_ids,
                            slice_write_id,
                            adopted_from_aborted: false,
                            reason: Some(reason),
                            recorded: RecordedEnding::default(),
                            post_warning_bytes,
                        }));
                    }
                }
            }
            Some(Stop::Interrupt(reason)) => {
                // #388: st and the drive write behind, so a second refusal's
                // block may be in an earlier file than this one. Where the
                // drive's position says so, those files are not whole on the
                // tape either, and resume writes them again.
                if matches!(verdict, Verdict::Failed(TapectlError::LbpRefusal(_))) {
                    if let Some(from) = locate_refused_file(
                        store,
                        &built.layout,
                        run_first_position,
                        entry.position as u32,
                    ) {
                        demote_positions_from(conn, &write_ids, from as usize)?;
                    }
                }
                mark_writes(conn, &write_ids, "interrupted")?;
                return Ok(ExecuteOutcome::Interrupted(InterruptedSession {
                    built,
                    volume_id,
                    write_ids,
                    slice_write_id,
                    adopted_from_aborted: false,
                    reason: Some(reason),
                    recorded: RecordedEnding::default(),
                    post_warning_bytes,
                }));
            }
        }

        // #420 (`volume-format-v3.md` §5.2 W4; `layout-session.md` "Deciding
        // the ending"): after every `Written` entry, the store's early
        // warning. The store retried every refused block itself (W2), so
        // this entry is whole, its filemark included. The warning is sticky
        // and this loop ends at the first entry that shows it, so that entry
        // is the one the warning came in. #388: while item 174's retry
        // re-sends the files before the one its refusal surfaced in, a
        // warning the store already held then came in that later file's
        // first attempt, not here.
        let warning = match (store.early_warning(), resending) {
            (Some(w), Some((surfaced, before))) if index < surfaced && Some(w) == before => None,
            (w, _) => w,
        };
        if let Some(warning) = warning {
            let position = entry.position as u32;
            if !matches!(entry.kind, ZoneKind::Slice { .. }) {
                // W6: a tape that ends inside its metadata holds no unit.
                let reason = format!(
                    "the drive's early warning (the end of the medium is near) came in tape \
                     file {position} ({}), before the first data slice: a tape that ends inside \
                     its metadata holds no unit, so the session aborts and the tape is left \
                     unsealed (volume-format-v3.md §5.2 W6). {} block write(s) were refused and \
                     retried; the warning came {} bytes into the tape. Write these units to \
                     another cartridge",
                    entry.kind.type_label(),
                    warning.refusals,
                    bytes_before_this_call + warning.bytes_at,
                );
                crate::progress::log(&reason);
                mark_writes(conn, &write_ids, "aborted")?;
                return Ok(ExecuteOutcome::Aborted(AbortedSession {
                    volume_id,
                    reason,
                }));
            }
            let ending = if position + 1 == planned_seal {
                Ending::Full
            } else {
                Ending::Short {
                    ended_after: position,
                }
            };
            // W5: committed before the seal's first block goes to the store.
            record_early_warning(
                conn,
                volume_id,
                &built.layout.label,
                position,
                &warning,
                bytes_before_this_call,
                post_warning_bytes,
                ending,
            )?;
            crate::progress::log(&match ending {
                Ending::Full => format!(
                    "the drive's early warning came in the last data slice (file {position}); \
                     sealing full at file {planned_seal}, as planned"
                ),
                Ending::Short { .. } => format!(
                    "the drive's early warning came in data slice {position}; writing no further \
                     data slice and sealing short at file {} (ended_after = {position})",
                    position + 1
                ),
            });
            phase.done();
            return Ok(ExecuteOutcome::Ready(ReadyToSeal {
                built,
                volume_id,
                write_ids,
                ending,
                warning_in_data: true,
                lbp_retried: retried,
                run_first_position,
            }));
        }
        index += 1;
    }

    phase.done();
    Ok(ExecuteOutcome::Ready(ReadyToSeal {
        built,
        volume_id,
        write_ids,
        ending: Ending::Full,
        warning_in_data: false,
        lbp_retried: retried,
        run_first_position,
    }))
}

/// The per-file log line's account of the time between files (issue #488;
/// the write-shaping note's §9 item 3), in milliseconds: `gap 1.2 ms` and
/// `position row 0.4 ms`, each only where it applies — no gap for the first
/// file this call writes, no position row for a file that is not a slice.
fn between_files(
    gap: Option<std::time::Duration>,
    position_row: Option<std::time::Duration>,
) -> String {
    let ms = |d: std::time::Duration| format!("{:.1} ms", d.as_secs_f64() * 1000.0);
    let parts: Vec<String> = gap
        .map(|g| format!("gap {}", ms(g)))
        .into_iter()
        .chain(position_row.map(|p| format!("position row {}", ms(p))))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("; {}", parts.join(", "))
    }
}

/// How one entry's write ended the session, when it did (issue #408).
enum Stop {
    /// A full medium or an L2 mismatch no sealed copy can replace: `aborted`,
    /// never resumed.
    Abort(String),
    /// Any other failure: `interrupted`, resumable once the cause is fixed.
    Interrupt(String),
    /// #388, ADR-0012 item 174: the drive refused a write with Logical Block
    /// Protection armed, and this run has not retried yet: return to the
    /// file holding the first block it did not accept and write on.
    Retry(String),
}

/// `volume read-slices --from` the sealed copies that hold these very slice
/// rows ([`staging::read_back_sources`]), by unit and `--version`, one
/// command per (unit, version) in first-seen order chained with ` && `
/// ([`staging::read_back_commands`]); `None` when there are no rows or any
/// has no such copy. What lets an open session continue: the resume sends
/// each slice read back from where the catalog records it (ADR-0012 item 350
/// Q44, [`InterruptedSession::follow_read_back`]).
fn read_back_of_rows(conn: &Connection, rows: &[i64]) -> Result<Option<String>> {
    let mut groups: Vec<(staging::SliceOwner, Vec<i64>)> = Vec::new();
    for id in rows {
        let owner = staging::slice_owner(conn, *id)?;
        match groups
            .iter_mut()
            .find(|(o, _)| o.unit_id == owner.unit_id && o.version == owner.version)
        {
            Some((_, ids)) => ids.push(*id),
            None => groups.push((owner, vec![*id])),
        }
    }
    let mut commands = Vec::new();
    for (owner, ids) in &groups {
        match staging::read_back_sources(conn, ids)? {
            Some(from) => commands.push(staging::read_back_commands(
                &owner.unit_name,
                owner.version,
                &from,
            )),
            None => return Ok(None),
        }
    }
    Ok((!commands.is_empty()).then(|| commands.join(" && ")))
}

/// Why a session aborts at tri-layer L2's mismatch of `entry` (streamed from
/// `path`). The first sentence is the one it has always been; for a staged
/// slice (W3, ADR-0012 item 347 Q18) it goes on to name the slice (its unit,
/// version and number, and the staged path), marks it
/// ([`staging::mark_hash_mismatch`]) so the next write refuses it before the
/// tape moves, and gives the remedy `volume write` gives a staged set that is
/// not whole ([`staging::incomplete_set_remedy`]). Never fails: what it
/// cannot learn it leaves out, and the session aborts either way. The first
/// send now goes through [`first_send_mismatch`] (item 352 Q51); this stays as
/// the abort's text for the tests that pin it.
#[cfg(test)]
fn hash_mismatch_reason(
    conn: &Connection,
    label: &str,
    entry: &LayoutEntry,
    path: &Path,
    expected: Option<&str>,
    actual: &str,
) -> String {
    let (head, slice) = mismatch_head(conn, label, entry, path, expected, actual);
    abort_reason(head, slice)
}

/// [`abort_reason`]'s text, from [`mismatch_head`]'s answer.
fn abort_reason(head: String, slice: Option<MismatchedSlice>) -> String {
    let Some(slice) = slice else {
        return head;
    };
    let marked = match &slice.marked {
        Ok(marker) => format!(
            "It is marked ({}), and a write refuses it before the tape moves until it \
             matches again.",
            marker.display()
        ),
        Err(e) => format!(
            "It could not be marked ({e}), so the next write will not refuse it before the \
             tape moves: replace it first."
        ),
    };
    match &slice.remedy {
        None => format!(
            "{head}. That file is the staged slice {}. {marked}",
            slice.staged
        ),
        Some(remedy) => format!("{head}. {} {marked} To replace it: {remedy}", slice.named),
    }
}

/// How a staged slice's mismatch on its FIRST send ends the session
/// (ADR-0012 item 352 Q51, extending item 350 Q44). Where a sealed copy holds
/// the slice row ([`staging::read_back_sources`]) the session is
/// interrupted, not aborted: its position stays `pending`, the slice stays
/// marked, and the remedy is `volume read-slices --from` the copy, then
/// `volume resume` ([`read_back_route`], the re-send's text). Where none
/// does, the abort stands (`v2-open-questions.md` §2.4), with
/// [`abort_reason`]'s text. Any other file's mismatch is the abort.
fn first_send_mismatch(
    conn: &Connection,
    label: &str,
    entry: &LayoutEntry,
    path: &Path,
    expected: Option<&str>,
    actual: &str,
) -> Stop {
    let (head, slice) = mismatch_head(conn, label, entry, path, expected, actual);
    if let Some(slice) = &slice {
        if let Some(read_back) = slice.read_back(conn) {
            return Stop::Interrupt(read_back_route("", &head, slice, label, &read_back));
        }
    }
    Stop::Abort(abort_reason(head, slice))
}

/// The text of an interrupted session over a marked slice a sealed copy holds
/// (item 350 Q44): shared by the re-send's ([`resend_mismatch`]) and the
/// first send's ([`first_send_mismatch`]) mismatch.
fn read_back_route(
    prefix: &str,
    head: &str,
    slice: &MismatchedSlice,
    label: &str,
    read_back: &str,
) -> String {
    let named = match &slice.remedy {
        None => format!("That file is the staged slice {}.", slice.staged),
        Some(_) => slice.named.clone(),
    };
    let marked = match &slice.marked {
        Ok(marker) => format!("It is marked ({}).", marker.display()),
        Err(e) => format!("It could not be marked ({e})."),
    };
    format!(
        "{prefix}{head}. {named} {marked} Volume \"{label}\"'s write session is left open, \
         and a sealed copy holds the slice: read it back with `{read_back}`, which \
         restores the same ciphertext to a path of its own that the catalog records; \
         `volume resume` sends the slice from there, checked against the hash the \
         session recorded. Then run `tapectl volume resume {label}`, which continues the \
         session."
    )
}

/// [`abort_reason`] for item 174's re-send (W3, ADR-0012 item 347
/// Q18), on either route into it: the resume's ([`resend_then_seal`]) and the
/// retried seal's ([`ReadyToSeal::seal_with_retry`]). The slice is named and
/// marked as on the first send, but what comes next differs (item 347 Q14):
/// the session is left open, and `volume resume` refuses the marked slice
/// before contact ([`InterruptedSession::marked_slice_refusal`], ADR-0012
/// item 349 Q38). So the text says what that refusal says (item 350 Q44):
/// when a sealed copy holds the slice row ([`staging::read_back_sources`]),
/// `volume read-slices --from` it, then `volume resume`, which sends the
/// slice read back from where the catalog records it; otherwise `volume
/// abort`, then the remedy, then `volume write` of the label (a slice staged
/// again cannot match the hash the session recorded on tape). It is
/// classified here, as the interrupted write it always was, so that
/// [`TapectlError::in_write_session`] leaves it as it is rather than adding
/// the `volume resume` tail. Any other file's mismatch is the bare reason,
/// left to the caller's classification as before.
///
/// [`resend_then_seal`]: InterruptedSession::resend_then_seal
fn resend_mismatch(
    conn: &Connection,
    label: &str,
    entry: &LayoutEntry,
    path: &Path,
    expected: Option<&str>,
    actual: &str,
) -> TapectlError {
    const RESEND: &str = "on the re-send after a refusal under Logical Block Protection, ";
    let (head, slice) = mismatch_head(conn, label, entry, path, expected, actual);
    let Some(slice) = slice else {
        return TapectlError::Other(format!("{RESEND}{head}"));
    };
    let named = match &slice.remedy {
        None => format!("That file is the staged slice {}.", slice.staged),
        Some(_) => slice.named.clone(),
    };
    let marked = match &slice.marked {
        Ok(marker) => format!("It is marked ({}).", marker.display()),
        Err(e) => format!("It could not be marked ({e})."),
    };
    if let Some(read_back) = slice.read_back(conn) {
        return TapectlError::WriteInterrupted(read_back_route(
            RESEND, &head, &slice, label, &read_back,
        ));
    }
    let replace = match &slice.remedy {
        Some(remedy) => format!("replace the slice: {remedy}"),
        None => "replace the slice".to_string(),
    };
    let write = crate::error::write_again_command(conn, label);
    let then = if slice.marked.is_ok() {
        format!(
            "Then run `{write}`: while the slice is still marked and does not match, it \
             refuses it by name before the tape moves; otherwise it writes the volume again \
             from the beginning."
        )
    } else {
        format!("Then run `{write}`, which writes the volume again from the beginning.")
    };
    TapectlError::WriteInterrupted(format!(
        "{RESEND}{head}. {named} {marked} Volume \"{label}\"'s write session is left open, but \
         `volume resume` refuses to send the slice while it is marked and does not match, no \
         sealed copy holds it to read back, and a slice staged again is new ciphertext, which \
         cannot match the hash the session already recorded on its tape. So clear the session \
         with `tapectl volume abort {label}`, then {replace}. {then}"
    ))
}

/// What [`abort_reason`], [`read_back_route`] and [`resend_mismatch`] say alike: the
/// mismatch itself, and for a staged slice what is known of it, the slice
/// marked ([`staging::mark_hash_mismatch`]) on the way. Never fails.
fn mismatch_head(
    conn: &Connection,
    label: &str,
    entry: &LayoutEntry,
    path: &Path,
    expected: Option<&str>,
    actual: &str,
) -> (String, Option<MismatchedSlice>) {
    let expected = expected.unwrap_or("no recorded hash");
    let head = format!(
        "hash mismatch at position {}: expected {expected}, got {actual}",
        entry.position
    );
    let ZoneKind::Slice { stage_slice_id } = entry.kind else {
        return (head, None);
    };
    let staged = path.display().to_string();
    let marked = staging::mark_hash_mismatch(
        path,
        &format!(
            "volume \"{label}\" wrote it as tape file {}",
            entry.position
        ),
    )
    .map_err(|e| e.to_string());
    let Ok(owner) = staging::slice_owner(conn, stage_slice_id) else {
        return (
            head,
            Some(MismatchedSlice {
                staged,
                named: String::new(),
                marked,
                remedy: None,
                stage_slice_id,
                owner: None,
            }),
        );
    };
    // The verdict this send holds (the slice did not hash): the remedy does
    // not hash it again, nor remove the mark just made should the file hash
    // right now (ADR-0012 item 350, Q14's nits).
    let remedy = staging::incomplete_set_remedy_knowing(
        conn,
        owner.unit_id,
        &owner.unit_name,
        owner.version,
        &owner.unit_status,
        None,
        &[stage_slice_id],
    )
    .unwrap_or_else(|e| format!("(the remedy could not be worked out: {e})"));
    let named = format!(
        "That file is slice {} of \"{}\" v{}, staged at {staged}: its bytes no longer match \
         the hash recorded when it was staged.",
        owner.slice_number, owner.unit_name, owner.version
    );
    (
        head,
        Some(MismatchedSlice {
            staged,
            named,
            marked,
            remedy: Some(remedy),
            stage_slice_id,
            owner: Some(owner),
        }),
    )
}

/// A staged slice whose bytes did not match ([`mismatch_head`]).
struct MismatchedSlice {
    /// The staged path, displayed.
    staged: String,
    /// The sentence naming the slice (number, unit, version, staged path);
    /// empty when its owner could not be read (`remedy` is `None` then).
    named: String,
    /// The mark's path, or why it could not be made.
    marked: std::result::Result<std::path::PathBuf, String>,
    /// [`staging::incomplete_set_remedy`]'s command, when the owner was read.
    remedy: Option<String>,
    /// The slice row (`stage_slices.id`).
    stage_slice_id: i64,
    /// Its owner, when it could be read.
    owner: Option<staging::SliceOwner>,
}

impl MismatchedSlice {
    /// `volume read-slices --from` a sealed copy that holds this very slice
    /// row ([`staging::read_back_sources`]), when there is one and the owner
    /// was read: what lets an open session continue (ADR-0012 item 350 Q44).
    /// Asked by [`resend_mismatch`] and [`first_send_mismatch`].
    fn read_back(&self, conn: &Connection) -> Option<String> {
        let owner = self.owner.as_ref()?;
        staging::read_back_sources(conn, &[self.stage_slice_id])
            .ok()
            .flatten()
            .map(|from| staging::read_back_commands(&owner.unit_name, owner.version, &from))
    }
}

fn entry_path(entry: &LayoutEntry) -> Result<&Path> {
    match &entry.source {
        ContentSource::Staged(p) | ContentSource::Materialized(p) => Ok(p.as_path()),
        ContentSource::Generated => Err(TapectlError::Other(format!(
            "execute: entry at position {} has ContentSource::Generated (v1-only; \
             build::build never produces this)",
            entry.position
        ))),
    }
}

/// Record a write-path quarantine as ONE act (issue #324): the observed
/// condition (ADR-0012's 2026-09-17 amendment, issue #242 — `status` is
/// never touched), every `writes` row of the session `aborted`, and the
/// `write_quarantined` event whose timestamp is the recorded abort
/// [`InterruptedSession::adopt_aborted`] must find later (ADR-0012,
/// 2026-09-23). All three commit together or not at all: a crash can no
/// longer leave `aborted` rows with no recorded abort, which `volume resume`
/// would refuse forever (`AbortedAdoption::NoRecordedAbort`). The event's
/// text has one writer, `quarantine::log_quarantine`, called here on the
/// transaction.
fn record_quarantine(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    write_ids: &[(i64, i64)],
    reason: QuarantineReason,
) -> Result<QuarantinedSession> {
    // IMMEDIATE, so no statement inside can meet a busy catalog, and the
    // whole act retried as one on a busy BEGIN (issue #377).
    busy::retry(BusyPolicy::DEFAULT, "a quarantine", || {
        let tx = busy::immediate_tx(conn)?;
        tx.execute(
            "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
            params![volume_id],
        )?;
        mark_writes_on(&tx, write_ids, "aborted")?;
        super::quarantine::log_quarantine(&tx, volume_id, label, &reason)?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(QuarantinedSession {
        volume_id,
        label: label.to_string(),
        reason,
    })
}

/// Move a session's `writes` rows to `status`. Retried on a busy catalog
/// (issue #377): this records where a tape session stopped, and losing it to
/// a 5-second lock wait would leave the rows claiming a state the tape is
/// not in. Idempotent, so safe to retry.
///
/// Never a `range` row, and never TO one (ADR-0012 items 121 and 288): it is
/// terminal and written only inside a passing
/// confirm's transaction, so an Inconclusive confirm's `interrupted` (or any
/// later mark) leaves them as they are.
///
/// Every row moves, or none does (#541): one IMMEDIATE transaction, retried
/// whole on a busy catalog, as #461 made the execute's `planned` flip. A
/// row-by-row UPDATE stopped part-way left a split session (some rows
/// `aborted`, the rest swept to `interrupted`) that `volume resume` adopted
/// as a subset. Inside a caller's own transaction, use [`mark_writes_on`].
fn mark_writes(conn: &Connection, write_ids: &[(i64, i64)], status: &str) -> Result<()> {
    busy::retry(BusyPolicy::DEFAULT, "a write session's status", || {
        let tx = busy::immediate_tx(conn)?;
        mark_writes_on(&tx, write_ids, status)?;
        tx.commit()?;
        Ok(())
    })
}

/// [`mark_writes`]'s statements, on a transaction the caller holds and
/// commits ([`record_quarantine`]'s).
fn mark_writes_on(tx: &Connection, write_ids: &[(i64, i64)], status: &str) -> Result<()> {
    debug_assert!(
        status != "range",
        "range is written only by a passing confirm"
    );
    for (write_id, _) in write_ids {
        // `range` (#478, ADR-0012 item 121) is a terminal outcome of a
        // passing confirm: nothing after it moves it.
        tx.execute(
            "UPDATE writes SET status = ?1 WHERE id = ?2 AND status <> 'range'",
            params![status, write_id],
        )?;
    }
    Ok(())
}

/// The features the session's frozen File 0 states in `requires`, which the
/// seal must state too (`volume-format-v3.md` §1.2: File 0's `[volume]` and
/// the seal's `[seal]` both state it). Every Layout 3 tape states
/// [`layout::REQUIRES`], the empty list (D1), and `build` took File 0's and
/// the seal placeholder's from it, so the full seal fits the placeholder.
///
/// Read from the materialized File 0 `build` froze, never from a new Layout
/// field (X7), so a session `rehydrate` rebuilt after a restart reads the
/// same bytes the tape holds. Plain `std::fs`: this is not a staged-file
/// read (`pass_count`). Fails closed: a File 0 that does not read, does not
/// parse, or states a list this tapectl never writes is an error before the
/// seal's first block, never a guess.
fn frozen_requires(layout: &super::layout_model::Layout) -> Result<&'static [&'static str]> {
    let entry = layout
        .entries
        .iter()
        .find(|e| matches!(e.kind, ZoneKind::IdThunk))
        .ok_or_else(|| TapectlError::Other("seal: layout has no id_thunk entry".into()))?;
    let ContentSource::Materialized(path) = &entry.source else {
        return Err(TapectlError::Other(
            "seal: the layout's File 0 is not a frozen file, so the seal cannot state the \
             `requires` File 0 states"
                .into(),
        ));
    };
    let raw = std::fs::read(path).map_err(|e| {
        TapectlError::Other(format!(
            "seal: cannot read the frozen File 0 at {} for its `requires`: {e}",
            path.display()
        ))
    })?;
    let claims =
        format::parse_id_thunk_claims(&String::from_utf8_lossy(format::without_nul_padding(&raw)))
            .map_err(|e| {
                TapectlError::Other(format!(
                    "seal: the frozen File 0 at {} does not parse for its `requires`: {e}",
                    path.display()
                ))
            })?;
    let features = layout::REQUIRES;
    if !claims
        .requires
        .iter()
        .map(String::as_str)
        .eq(features.iter().copied())
    {
        return Err(TapectlError::Other(format!(
            "seal: the frozen File 0 at {} states requires = {:?}, which is not the list this \
             tapectl writes ({:?}); the seal must state what File 0 states, so it is not \
             written",
            path.display(),
            claims.requires,
            layout::REQUIRES,
        )));
    }
    Ok(features)
}

/// The planned seal position M: the Layout's `seal_marker` entry.
fn planned_seal_position(layout: &super::layout_model::Layout) -> Result<u32> {
    layout
        .entries
        .iter()
        .find(|e| matches!(e.kind, ZoneKind::SealMarker))
        .map(|e| e.position as u32)
        .ok_or_else(|| TapectlError::Other("layout has no seal_marker entry".into()))
}

/// What a passing confirm records for one `writes` row (#420, #478).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Split {
    /// The tape holds the stage set whole: a copy of it.
    Completed,
    /// The tape holds some, not all, of the set's slices: the run from
    /// `first_slice` to `last_slice` (ADR-0012 items 121 and 288).
    Range { first_slice: i64, last_slice: i64 },
    /// Nothing of the set counts on this tape: planned and not written.
    Unwritten,
}

/// The three-way split of every row of a write (#478; ADR-0012 items 121,
/// 128 and 288, `layout-session.md` "Confirm of a short ending",
/// `volume-format-v3.md` §5.3): of every slice of `write_id`'s stage set, 1
/// to N, those `written` on this volume at a position at or before
/// `ended_after` (K on a short seal, M-1 on a full one). All N: `completed`
/// (item 93's middle tape). At least one: `range`, the stretch from the lowest
/// to the highest of them. None: [`Split::Unwritten`]. A set with no slice
/// rows has every slice here.
pub(crate) fn span_split(conn: &Connection, write_id: i64, ended_after: u32) -> Result<Split> {
    let (slices, held, first, last): (i64, i64, Option<i64>, Option<i64>) = conn.query_row(
        "SELECT COUNT(DISTINCT sl.id), COUNT(DISTINCT wp.stage_slice_id),
                MIN(CASE WHEN wp.id IS NOT NULL THEN sl.slice_number END),
                MAX(CASE WHEN wp.id IS NOT NULL THEN sl.slice_number END)
           FROM writes w
           JOIN stage_slices sl ON sl.stage_set_id = w.stage_set_id
           LEFT JOIN write_positions wp
                  ON wp.write_id = w.id AND wp.stage_slice_id = sl.id
                 AND wp.status = 'written' AND CAST(wp.position AS INTEGER) <= ?2
          WHERE w.id = ?1",
        params![write_id, ended_after],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(match (first, last) {
        _ if held == slices => Split::Completed,
        (Some(first_slice), Some(last_slice)) => Split::Range {
            first_slice,
            last_slice,
        },
        _ => Split::Unwritten,
    })
}

/// The `write_early_warning` event (`layout-session.md`, "The
/// `write_early_warning` event"; §5.2 W5): one `events` row, committed after
/// entry K's cursor row is `written` and before the seal's first block goes
/// to the store. `new_value` is K, the `ended_after` the session seals at;
/// `details` is the wear record of ADR-0012 item 98, in the spec's key
/// order. `bytes_at` counts from the beginning of the tape:
/// `bytes_before_this_call` (the Layout's padded sizes of every file before
/// the first entry this process wrote) plus the store's own.
#[allow(clippy::too_many_arguments)]
fn record_early_warning(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    ended_after: u32,
    warning: &EarlyWarning,
    bytes_before_this_call: u64,
    post_warning_bytes: Option<u64>,
    ending: Ending,
) -> Result<()> {
    let details = format!(
        "{{\"bytes_at\": {}, \"refusals\": {}, \"post_warning_bytes\": {}, \"seal\": \"{}\"}}",
        bytes_before_this_call + warning.bytes_at,
        warning.refusals,
        post_warning_bytes.map_or_else(|| "null".to_string(), |p| p.to_string()),
        match ending {
            Ending::Full => "full",
            Ending::Short { .. } => "short",
        }
    );
    let new_value = ended_after.to_string();
    busy::retry(BusyPolicy::DEFAULT, "the early warning's event", || {
        crate::db::events::log_event(
            conn,
            "volume",
            volume_id,
            Some(label),
            "write_early_warning",
            Some("ended_after"),
            None,
            Some(&new_value),
            Some(&details),
            None,
        )
    })?;
    Ok(())
}

/// What the catalog records of how a session on `volume_id` ended (#420,
/// `layout-session.md` "Resume after a crash past the warning"):
/// `volumes.ended_after`, and the K of the latest `write_early_warning`
/// event for the volume whose timestamp is at or after the session's
/// `started_at` (the earliest of its rows').
fn recorded_ending(
    conn: &Connection,
    volume_id: i64,
    write_ids: &[(i64, i64)],
) -> Result<RecordedEnding> {
    let ended_after: Option<i64> = conn.query_row(
        "SELECT ended_after FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    let mut started_at: Option<String> = None;
    for (write_id, _) in write_ids {
        let row: Option<String> = conn.query_row(
            "SELECT started_at FROM writes WHERE id = ?1",
            params![write_id],
            |r| r.get(0),
        )?;
        if let Some(row) = row {
            if started_at.as_ref().is_none_or(|s| row < *s) {
                started_at = Some(row);
            }
        }
    }
    let warning: Option<(i64, Option<String>)> = match started_at {
        None => None,
        Some(started_at) => conn
            .query_row(
                "SELECT id, new_value FROM events
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND action = 'write_early_warning' AND timestamp >= ?2
                 ORDER BY id DESC LIMIT 1",
                params![volume_id, started_at],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
    };
    let warning_at = warning
        .as_ref()
        .and_then(|(_, k)| k.as_deref())
        .and_then(|k| k.parse::<u32>().ok());
    // #531: a refusal under Logical Block Protection recorded after the
    // warning (ADR-0012 item 186 records each one the moment it is met).
    let refusal_after_warning = match (&warning, warning_at) {
        (Some((warning_id, _)), Some(_)) => conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM events
                            WHERE entity_type = 'volume' AND entity_id = ?1
                              AND action = ?2 AND id > ?3)",
            params![volume_id, crate::db::events::WRITE_LBP_REFUSAL, warning_id],
            |r| r.get(0),
        )?,
        _ => false,
    };
    Ok(RecordedEnding {
        ended_after,
        warning_at,
        refusal_after_warning,
    })
}

/// Move this session's `write_positions` at Layout position `from` or later
/// back to `pending` (issue #403): the medium does not hold them, whatever
/// the catalog recorded.
fn demote_positions_from(conn: &Connection, write_ids: &[(i64, i64)], from: usize) -> Result<()> {
    for (write_id, _) in write_ids {
        busy::retry(BusyPolicy::DEFAULT, "a resume's write positions", || {
            Ok(conn.execute(
                "UPDATE write_positions
                 SET status = 'pending', written_at = NULL, sha256_on_volume = NULL
                 WHERE write_id = ?1 AND CAST(position AS INTEGER) >= ?2",
                params![write_id, from as i64],
            )?)
        })?;
    }
    Ok(())
}

/// The two-case cursor rule's slice count: how many `write_positions` rows
/// across this session's `writes` rows are already `'written'`. Zero means
/// restart from BOT; any other value feeds `front_zone_len + written_slices`
/// (`docs/design/layout-session.md`'s Resume rule).
fn count_written_slices(conn: &Connection, write_ids: &[(i64, i64)]) -> Result<usize> {
    let mut total: i64 = 0;
    for (write_id, _) in write_ids {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM write_positions WHERE write_id = ?1 AND status = 'written'",
            params![write_id],
            |r| r.get(0),
        )?;
        total += n;
    }
    Ok(total as usize)
}

/// A snapshot the seal promoted to `current`: its id, the status it had,
/// and the unit name and tenant its audit row names (issue #58).
pub(crate) type SealedPromotion = (i64, String, String, i64);

/// Promote each of `snapshots` from `created` or `staged` to `current`, in
/// the seal's transaction `tx` (a confirm's seal, or `volume resume`'s
/// adoption of a lost write). The pre-flip status is read BEFORE the update
/// so the audit row records a real old->new transition rather than
/// guessing, and so nothing is logged when the guard matches no row. A
/// failed read of that status fails the seal's transaction, as any other
/// statement in it does.
pub(crate) fn promote_sealed_snapshots(
    tx: &Connection,
    snapshots: &[i64],
) -> Result<Vec<SealedPromotion>> {
    let mut promoted = Vec::new();
    for &snapshot_id in snapshots {
        let (old_status, unit_name, tenant_id): (String, String, i64) = tx.query_row(
            "SELECT s.status, u.name, u.tenant_id
             FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE s.id = ?1",
            params![snapshot_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let changed = tx.execute(
            "UPDATE snapshots SET status = 'current'
             WHERE id = ?1 AND status IN ('created', 'staged')",
            params![snapshot_id],
        )?;
        if changed > 0 {
            promoted.push((snapshot_id, old_status, unit_name, tenant_id));
        }
    }
    Ok(promoted)
}

/// The audit rows of [`promote_sealed_snapshots`], written AFTER the seal's
/// commit, and a failure warned about rather than propagated (issue #58):
/// the audit trail is advisory, the seal record is not. `done` opens the
/// warning ("sealed successfully", "adopted").
pub(crate) fn log_sealed_promotions(conn: &Connection, promoted: Vec<SealedPromotion>, done: &str) {
    for (snapshot_id, old_status, unit_name, tenant_id) in promoted {
        if let Err(e) = crate::db::events::log_field_change(
            conn,
            "snapshot",
            snapshot_id,
            &unit_name,
            "sealed_current",
            "status",
            Some(&old_status),
            "current",
            Some(tenant_id),
        ) {
            tracing::warn!(
                snapshot_id,
                unit = %unit_name,
                error = %e,
                "{done}, but the snapshot-promotion audit row could not be written"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::store::MemStore;

    /// Review round 9 W3 (ADR-0012 item 359): the flags a resume names quote
    /// a location with a space.
    #[test]
    fn a_write_intents_flags_quote_a_location_name_with_spaces() {
        let intent = WriteIntent {
            move_to: Some(" safe at home ".into()),
            ..WriteIntent::default()
        };
        assert_eq!(intent.flags(), ["--move-to 'safe at home'"]);
        let intent = WriteIntent {
            for_location: Some("safe at home".into()),
            move_to: Some("safe at home".into()),
            ..WriteIntent::default()
        };
        assert_eq!(intent.flags(), ["--for-location 'safe at home'"]);
    }

    /// Review 15 X2-3: the intent is made durable whole, its directory
    /// entry with its bytes (`staging::make_durable`), or a crash could
    /// lose the file and a resume read "no intent" for it.
    #[test]
    fn the_write_intent_is_made_durable_with_its_directory_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        crate::staging::durability::take();
        WriteIntent::default().record(dir.path()).unwrap();
        assert_eq!(
            crate::staging::durability::take(),
            [crate::staging::durability::Event::Synced(
                dir.path().join(WRITE_INTENT_FILE)
            )]
        );
    }

    use crate::volume::build::{self, BuildInputs, BuildSlice, TenantInfo};
    use rusqlite::params;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tempfile::TempDir;

    /// S6 (ADR-0012 item 339): a snapshot whose pre-flip status cannot be
    /// read fails the seal's promotion, as any other statement in its
    /// transaction does. Before, a confirm read it with `.ok()`, promoted
    /// the snapshot and silently wrote no audit row for it.
    #[test]
    fn a_promotion_whose_status_cannot_be_read_fails() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-uuid', 'u', ?1, '/u', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/u', 0, 0)",
            params![unit_id],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();
        conn.execute_batch("ALTER TABLE units RENAME COLUMN name TO name_gone")
            .unwrap();

        let err = promote_sealed_snapshots(&conn, &[snapshot_id]).unwrap_err();
        assert!(err.to_string().contains("name"), "{err}");
    }

    const BS: u64 = 512 * 1024;

    fn sha_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    /// A fully seeded fixture: an in-memory DB with one operator tenant, one
    /// content tenant ("alpha") with one unit/snapshot/stage_set/2 staged
    /// slices (real bytes on disk, matching the recorded hashes so
    /// `validate`'s tri-layer L1 passes), one volume row, and the
    /// `BuiltLayout` + `KeyAvailability` + `BuildUnit` list a session needs.
    /// The two `TempDir` guards (slice source files, session materialize
    /// dir) must outlive anything built from the returned `BuiltLayout`.
    struct Fixture {
        conn: Connection,
        built: BuiltLayout,
        keys: KeyAvailability,
        units: Vec<BuildUnit>,
        volume_id: i64,
        /// What `built` was built from, so a test can build the same
        /// volume's session again — a second attempt (issue #401).
        inputs: BuildInputs,
        _slices_dir: tempfile::TempDir,
        _session_dir: tempfile::TempDir,
    }

    impl Fixture {
        /// The same volume's Layout built again into a fresh session
        /// directory — what a second `volume write` of the label builds.
        fn rebuild(&self) -> (BuiltLayout, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let built = build::build(&self.inputs, dir.path()).unwrap();
            (built, dir)
        }
    }

    fn make_fixture() -> Fixture {
        make_fixture_on(db::open_memory().unwrap())
    }

    /// [`make_fixture`] on a given connection — a file-backed `db::open`
    /// when a test needs a second connection to contend with (issue #377).
    fn make_fixture_on(conn: Connection) -> Fixture {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('operator', 1, 'active')",
            [],
        )
        .unwrap();
        let operator_id = conn.last_insert_rowid();
        let op_key = crate::crypto::keys::generate_keypair();
        conn.execute(
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
             VALUES (?1, 'operator-key', ?2, ?3, 'primary', 1)",
            params![operator_id, op_key.fingerprint, op_key.public_key],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alpha', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        let tenant_key = crate::crypto::keys::generate_keypair();
        conn.execute(
            "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
             VALUES (?1, 'alpha-key', ?2, ?3, 'primary', 1)",
            params![tenant_id, tenant_key.fingerprint, tenant_key.public_key],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('unit-uuid-1', 'unit-alpha', ?1, '/tmp/unit-alpha', 'active')",
            params![tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/unit-alpha', 1, 32)",
            params![unit_id],
        )
        .unwrap();
        let snapshot_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snapshot_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('SESSTEST', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
            [],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();

        let slices_dir = tempfile::tempdir().unwrap();
        let slice_1 = fake_slice(
            &conn,
            slices_dir.path(),
            stage_set_id,
            1,
            b"first staged slice bytes",
        );
        let slice_2 = fake_slice(
            &conn,
            slices_dir.path(),
            stage_set_id,
            2,
            b"second staged slice bytes, a bit longer",
        );

        let build_unit = BuildUnit {
            stage_set_id,
            snapshot_id,
            unit_name: "unit-alpha".to_string(),
            unit_uuid: "unit-uuid-1".to_string(),
            tenant_id,
            tar_version: None,
            recorded: Default::default(),
            stream_bytes: 0,
            compression: None,
            snapshot_version: 1,
            slices: vec![slice_1, slice_2],
            span: None,
        };

        let inputs = BuildInputs {
            tables: None,
            label: "SESSTEST".to_string(),
            volume_uuid: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            media_type: "LTO-6".to_string(),
            tapectl_version: "0.1.0-test".to_string(),
            created_at: "2026-07-22T20:09:00Z".to_string(),
            block_size: BS,
            usable_bytes: 1000 * BS,
            enospc_buffer: BS,
            nominal_capacity: 2_500_000_000_000,
            mam_capacity: 0,
            mam_manufacturer: String::new(),
            mam_serial: String::new(),
            cartridge_identity_source: None,
            mam_length: 0,
            mam_loads: 0,
            units: vec![build_unit.clone()],
            tenants: vec![TenantInfo {
                tenant_id,
                tenant_name: "alpha".to_string(),
                public_keys: vec![tenant_key.public_key],
            }],
            operator_public_keys: vec![op_key.public_key],
            escrow_public_key: None,
            catalog_db_path: None,
            index: None,
        };

        let session_dir = tempfile::tempdir().unwrap();
        let built = build::build(&inputs, session_dir.path()).unwrap();

        let keys = KeyAvailability {
            tenant_ids: vec![tenant_id],
            tenants_with_active_key: [tenant_id].into_iter().collect(),
            operator_key_present: true,
            escrow_recipient_present: None,
            stage_sets_lacking_escrow: None,
        };

        Fixture {
            conn,
            built,
            keys,
            units: vec![build_unit],
            volume_id,
            inputs,
            _slices_dir: slices_dir,
            _session_dir: session_dir,
        }
    }

    /// Inserts a real `stage_slices` row (so `write_positions`'s FK on
    /// `stage_slice_id` is satisfiable) and writes the matching bytes to
    /// disk, returning a `BuildSlice` with the DB-assigned `slice_id`.
    fn fake_slice(
        conn: &Connection,
        dir: &Path,
        stage_set_id: i64,
        slice_number: i64,
        content: &[u8],
    ) -> BuildSlice {
        let sha_plain = sha_hex(b"plaintext hash is not exercised by this fixture");
        let sha_enc = sha_hex(content);
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                stage_set_id,
                slice_number,
                content.len() as i64,
                content.len() as i64,
                sha_plain,
                sha_enc,
            ],
        )
        .unwrap();
        let slice_id = conn.last_insert_rowid();

        let path = dir.join(format!("slice_{slice_id}.age"));
        std::fs::File::create(&path)
            .unwrap()
            .write_all(content)
            .unwrap();
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
            params![path.to_string_lossy(), slice_id],
        )
        .unwrap();

        BuildSlice {
            continues: false,
            slice_id,
            slice_number,
            size_bytes: content.len() as i64,
            encrypted_bytes: content.len() as i64,
            sha256_plain: sha_plain,
            sha256_encrypted: sha_enc,
            staging_path: path,
        }
    }

    /// A `MemStore` whose readback lets another command's catalog write land
    /// in the middle of confirm: an operator's `volume abort` (the race issue
    /// #376 (c) names) or a `volume retire` (issue #461). `sql` takes the
    /// volume id as `?1`.
    struct ChangesDuringConfirm<'c> {
        inner: MemStore,
        conn: &'c Connection,
        volume_id: i64,
        sql: &'static str,
    }

    impl Store for ChangesDuringConfirm<'_> {
        crate::delegate_store!(inner: capacity, execute, read_file, reposition_for_resume, early_warning, eod_at_or_before, files_on_medium);
        fn confirm_with(
            &mut self,
            layout: &crate::volume::layout_model::Layout,
            plan: ConfirmPlan,
        ) -> Result<Evidence> {
            self.conn
                .execute(self.sql, params![self.volume_id])
                .unwrap();
            self.inner.confirm_with(layout, plan)
        }
    }

    /// Issue #376 (c): confirm's completion no longer overwrites an abort
    /// that landed during the readback. The readback passes, but the seal
    /// transaction finds the rows moved, rolls back and says so: `writes`
    /// stay `aborted`, the volume is not `sealed`, no snapshot is promoted.
    #[test]
    fn confirm_does_not_complete_a_session_aborted_during_its_readback() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).unwrap();
        let mut racing = ChangesDuringConfirm {
            inner: store,
            conn: &f.conn,
            volume_id: f.volume_id,
            sql: "UPDATE writes SET status = 'aborted' WHERE volume_id = ?1",
        };
        let err = match sealed_pending.confirm(&f.conn, &mut racing, Tier::Integrity) {
            Err(e) => e,
            Ok(_) => panic!("confirm must not complete a session aborted under it"),
        };
        assert!(
            err.to_string().contains("changed while it ran"),
            "must name the abort that got there first: {err}"
        );
        let statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(statuses.iter().all(|s| s == "aborted"), "{statuses:?}");
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(volume_status, "sealed", "nothing sealed over the abort");
    }

    /// Issue #461: confirm's seal UPDATE is guarded by `status =
    /// 'initialized'`. A `volume retire` that lands during the readback moves
    /// the volume to `retired`; the readback still passes, but the seal
    /// transaction finds the volume changed, rolls back and says so. The
    /// retired volume stays `retired` (it is not resurrected as a copy),
    /// the `writes` rows are not completed and no snapshot is promoted.
    #[test]
    fn confirm_does_not_seal_a_volume_retired_during_its_readback() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).unwrap();
        let mut racing = ChangesDuringConfirm {
            inner: store,
            conn: &f.conn,
            volume_id: f.volume_id,
            sql: "UPDATE volumes SET status = 'retired' WHERE id = ?1",
        };
        let err = match sealed_pending.confirm(&f.conn, &mut racing, Tier::Integrity) {
            Err(e) => e,
            Ok(_) => panic!("confirm must not seal a volume retired under it"),
        };
        let text = err.to_string();
        assert!(
            text.contains("the volume changed while it ran") && text.contains("now `retired`"),
            "must name the change that got there first: {text}"
        );
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume_status, "retired", "not resurrected as sealed");
        let writes: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !writes.is_empty() && writes.iter().all(|s| s != "completed"),
            "the seal transaction rolled back, so no write completed: {writes:?}"
        );
        let promoted: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM snapshots WHERE status = 'current'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(promoted, 0, "no snapshot was promoted over the retirement");
    }

    /// A `MemStore` that, on the first entry it is asked to write, has
    /// another connection take the catalog's write lock and hold it for
    /// `hold` — a second tapectl process's long finalization landing
    /// mid-tape (issue #377 item 2).
    struct CatalogLockedMidWrite {
        inner: MemStore,
        db_path: std::path::PathBuf,
        hold: std::time::Duration,
        holder: Option<std::thread::JoinHandle<()>>,
    }

    impl Store for CatalogLockedMidWrite {
        crate::delegate_store!(inner: capacity, read_file, reposition_for_resume, early_warning, eod_at_or_before, files_on_medium);
        fn execute(&mut self, src: &mut dyn std::io::Read, len: u64, sync: bool) -> Result<u64> {
            if self.holder.is_none() {
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();
                let (path, hold) = (self.db_path.clone(), self.hold);
                self.holder = Some(std::thread::spawn(move || {
                    let c = Connection::open(&path).unwrap();
                    c.execute_batch("BEGIN IMMEDIATE").unwrap();
                    ready_tx.send(()).unwrap();
                    std::thread::sleep(hold);
                    c.execute_batch("COMMIT").unwrap();
                }));
                ready_rx.recv().unwrap();
            }
            self.inner.execute(src, len, sync)
        }
    }

    /// Issue #377 item 2: another connection holds the write lock for ten
    /// times this connection's busy_timeout while the tape is being
    /// written. Before, the first slice's `write_positions` UPDATE failed
    /// and stopped the drive; now it waits the lock out and the session
    /// reaches Ready with every slice recorded `written`.
    #[test]
    fn a_catalog_lock_mid_write_is_waited_out_not_fatal() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");
        let f = make_fixture_on(db::open(&db_path).unwrap());
        f.conn.pragma_update(None, "busy_timeout", 50).unwrap();
        let mut store = CatalogLockedMidWrite {
            inner: MemStore::new(BS as usize),
            db_path,
            hold: std::time::Duration::from_millis(500),
            holder: None,
        };
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let outcome = planned
            .execute(&f.conn, &mut store)
            .expect("a busy catalog mid-write must be waited out");
        assert!(matches!(outcome, ExecuteOutcome::Ready(_)));
        store.holder.take().unwrap().join().unwrap();
        let unwritten: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions WHERE status != 'written'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unwritten, 0, "every slice's cursor row must be recorded");
    }

    /// Issue #461: the `planned` -> `in_progress` flip waits out a busy
    /// catalog. Another connection holds the write lock for eight times this
    /// connection's busy_timeout, BEFORE `execute` begins; the flip used to
    /// be a bare `conn.execute` per row and failed at the first.
    #[test]
    fn the_planned_flip_waits_out_a_busy_catalog() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("tapectl.db");
        let f = make_fixture_on(db::open(&db_path).unwrap());
        f.conn.pragma_update(None, "busy_timeout", 50).unwrap();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let c = Connection::open(&db_path).unwrap();
            c.execute_batch("BEGIN IMMEDIATE").unwrap();
            ready_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
            c.execute_batch("COMMIT").unwrap();
        });
        ready_rx.recv().unwrap();

        let outcome = planned
            .execute(&f.conn, &mut store)
            .expect("a busy catalog at the session's start must be waited out");
        assert!(matches!(outcome, ExecuteOutcome::Ready(_)));
        holder.join().unwrap();
        let statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !statuses.is_empty() && statuses.iter().all(|s| s == "in_progress"),
            "every row flipped: {statuses:?}"
        );
    }

    /// Issue #461: a failure part-way through the flip leaves NO row flipped.
    /// A second `writes` row is added to the plan by hand and a trigger fails
    /// the UPDATE of that one, so the first row's UPDATE has already run when
    /// the error comes. Per-row autocommit left the first `in_progress`
    /// (swept to `interrupted` by the next open, and adopted by a resume that
    /// had no row for the second one's slices); one transaction rolls it
    /// back. The resume afterwards has nothing to adopt and does not panic.
    ///
    /// Negative control (run by hand, not committed): make the flip a
    /// `conn.execute` per row again and the first assertion shows
    /// `["in_progress", "planned"]`.
    #[test]
    fn a_failure_part_way_through_the_planned_flip_leaves_no_row_flipped() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let mut planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let first_write_id = planned.write_ids[0].0;

        // A second unit's write, planned on the same volume.
        let unit_id: i64 = f
            .conn
            .query_row("SELECT id FROM units WHERE name = 'unit-alpha'", [], |r| {
                r.get(0)
            })
            .unwrap();
        f.conn
            .execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, 2, 'staged', '/tmp/unit-alpha', 1, 32)",
                params![unit_id],
            )
            .unwrap();
        let snapshot_id = f.conn.last_insert_rowid();
        f.conn
            .execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snapshot_id],
            )
            .unwrap();
        let stage_set_id = f.conn.last_insert_rowid();
        f.conn
            .execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'planned')",
                params![stage_set_id, snapshot_id, f.volume_id],
            )
            .unwrap();
        let second_write_id = f.conn.last_insert_rowid();
        planned.write_ids.push((second_write_id, snapshot_id));
        f.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_the_second_flip BEFORE UPDATE OF status ON main.writes
                 WHEN NEW.id = {second_write_id} AND NEW.status = 'in_progress'
                 BEGIN SELECT RAISE(ABORT, 'injected failure on the second row'); END;"
            ))
            .unwrap();

        let err = match planned.execute(&f.conn, &mut store) {
            Err(e) => e,
            Ok(_) => panic!("the flip's failure must fail the execute"),
        };
        assert!(
            err.to_string().contains("injected failure"),
            "the injected failure is what stopped it: {err}"
        );
        let status_of = |id: i64| -> String {
            f.conn
                .query_row(
                    "SELECT status FROM writes WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            [status_of(first_write_id), status_of(second_write_id)],
            ["planned", "planned"],
            "all rows or none: the first row's flip rolled back with the second's failure"
        );
        assert!(
            store.files.is_empty(),
            "the failure came before any byte reached the tape"
        );

        // A resume afterwards finds nothing to adopt, and does not panic.
        assert!(InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .is_none());
        assert_eq!(
            resume_admission(&f.conn, f.volume_id).unwrap(),
            ResumeAdmission::Nothing
        );
    }

    /// Issue #541: `mark_writes` moves a session's rows in one transaction,
    /// as #461 made the `planned` flip. A per-row UPDATE stopped part-way
    /// (a kill, a catalog busy past its budget; here a trigger failing the
    /// second row's UPDATE) left the first row `aborted` and the rest
    /// `in_progress`, which the next open sweeps to `interrupted`: a split
    /// session, adopted by `volume resume` as a subset that then panicked.
    #[test]
    fn a_failure_part_way_through_marking_a_session_leaves_no_row_marked() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let mut write_ids = planned.write_ids.clone();
        let first_write_id = write_ids[0].0;

        // A second unit's write, planned on the same volume, in progress.
        let unit_id: i64 = f
            .conn
            .query_row("SELECT id FROM units WHERE name = 'unit-alpha'", [], |r| {
                r.get(0)
            })
            .unwrap();
        f.conn
            .execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, 2, 'staged', '/tmp/unit-alpha', 1, 32)",
                params![unit_id],
            )
            .unwrap();
        let snapshot_id = f.conn.last_insert_rowid();
        f.conn
            .execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snapshot_id],
            )
            .unwrap();
        let stage_set_id = f.conn.last_insert_rowid();
        f.conn
            .execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'in_progress')",
                params![stage_set_id, snapshot_id, f.volume_id],
            )
            .unwrap();
        let second_write_id = f.conn.last_insert_rowid();
        write_ids.push((second_write_id, snapshot_id));
        f.conn
            .execute(
                "UPDATE writes SET status = 'in_progress' WHERE id = ?1",
                params![first_write_id],
            )
            .unwrap();
        f.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_the_second_mark BEFORE UPDATE OF status ON main.writes
                 WHEN NEW.id = {second_write_id} AND NEW.status = 'aborted'
                 BEGIN SELECT RAISE(ABORT, 'injected failure on the second row'); END;"
            ))
            .unwrap();

        let err = mark_writes(&f.conn, &write_ids, "aborted")
            .expect_err("the second row's failure fails the marking");
        assert!(
            err.to_string().contains("injected failure"),
            "the injected failure is what stopped it: {err}"
        );
        let status_of = |id: i64| -> String {
            f.conn
                .query_row(
                    "SELECT status FROM writes WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            [status_of(first_write_id), status_of(second_write_id)],
            ["in_progress", "in_progress"],
            "all rows or none: the first row's mark rolled back with the second's failure"
        );

        // Positive control: without the trigger the same call marks both.
        f.conn
            .execute_batch("DROP TRIGGER temp.fail_the_second_mark;")
            .unwrap();
        mark_writes(&f.conn, &write_ids, "aborted").unwrap();
        assert_eq!(
            [status_of(first_write_id), status_of(second_write_id)],
            ["aborted", "aborted"]
        );
    }

    /// Issue #417: execute reads every staged file through `DropBehind`,
    /// so a cartridge's worth of slices does not fill the host's page cache
    /// on the way to the tape. Before, a plain `File::open`.
    #[test]
    fn execute_reads_the_staged_files_through_drop_behind() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let slices: Vec<std::path::PathBuf> = f
            .units
            .iter()
            .flat_map(|u| u.slices.iter().map(|s| s.staging_path.clone()))
            .collect();
        assert!(
            !slices.is_empty(),
            "positive control: the fixture stages slices"
        );
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        crate::util::page_cache_log::take();
        match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(_) => {}
            _ => panic!("expected Ready"),
        }
        let read = crate::util::page_cache_log::take();
        for slice in &slices {
            assert!(
                read.contains(slice),
                "{} was not read through DropBehind: {read:?}",
                slice.display()
            );
        }
    }

    /// Issue #394 (`docs/design/threat-model.md` §2, ADR-0012 2026-10-06
    /// item 14): every file of a volume ends with an immediate filemark and
    /// the seal marker — the last — with a synchronous one, which flushes
    /// the drive's buffer to the medium before the catalog records the
    /// seal. The power baseline rests on this, so it is pinned.
    #[test]
    fn only_the_seal_marker_is_written_with_a_synchronous_filemark() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let seal_position = f
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::SealMarker))
            .unwrap();
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready"),
        };
        assert!(
            store.syncs.iter().all(|s| !s),
            "every file before the seal ends with an immediate filemark: {:?}",
            store.syncs
        );
        ready.seal(&mut store).unwrap();
        let synced: Vec<usize> = store
            .syncs
            .iter()
            .enumerate()
            .filter(|(_, s)| **s)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            synced,
            [seal_position],
            "only the seal marker's filemark is synchronous"
        );
        assert_eq!(
            store.syncs.len(),
            seal_position + 1,
            "the seal is the last file"
        );
    }

    // --- behavior 1: happy path over MemStore ends Sealed ----------------

    #[test]
    fn happy_path_over_memstore_ends_sealed_with_correct_db_rows() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let expected_file_count = f.built.layout.entries.len();

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .expect("validate should pass for a well-formed fixture");
        let planned = validated
            .plan(&f.conn, f.volume_id, &f.units)
            .expect("plan should insert writes/write_positions rows");
        let ready = match planned
            .execute(&f.conn, &mut store)
            .expect("execute should not error")
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");
        let outcome = sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not error");

        let sealed = match outcome {
            ConfirmOutcome::Sealed(s) => s,
            ConfirmOutcome::Quarantined(q) => panic!(
                "expected Sealed on a happy-path MemStore run, got Quarantined: {:?}",
                match q.reason {
                    QuarantineReason::ConfirmFailed(e) => format!("{:?}", e.mismatches),
                    other => format!("{other:?}"),
                }
            ),
            ConfirmOutcome::Inconclusive(inc) => panic!(
                "expected Sealed on a happy-path MemStore run, got Inconclusive: {:?}",
                inc.evidence.mismatches
            ),
        };
        assert_eq!(sealed.volume_id, f.volume_id);
        assert_eq!(sealed.label, "SESSTEST");

        // --- DB row assertions ---
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume_status, "sealed");

        let write_statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(write_statuses.len(), 1, "one unit => one writes row");
        assert_eq!(write_statuses[0], "completed");

        let snapshot_status: String = f
            .conn
            .query_row("SELECT status FROM snapshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(snapshot_status, "current");

        let written_positions: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions WHERE status = 'written'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(written_positions, 2, "both staged slices recorded written");

        let vs_count: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM verification_sessions WHERE volume_id = ?1 AND outcome = 'passed' AND verify_type = 'full'",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vs_count, 1);

        // The store actually holds every entry, seal marker included.
        assert_eq!(store.files.len(), expected_file_count);

        // Issue #58: the created/staged -> current promotion is auditable.
        // Before this, confirm logged only a volume-level `write_completed`,
        // so `events` could not answer when or why a snapshot became current
        // — the transition that makes it count as coverage.
        let (action, field, old_value, new_value): (
            String,
            String,
            Option<String>,
            Option<String>,
        ) = f
            .conn
            .query_row(
                "SELECT action, field, old_value, new_value FROM events
                     WHERE entity_type = 'snapshot' AND action = 'sealed_current'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("confirm must log the snapshot promotion");
        assert_eq!(action, "sealed_current");
        assert_eq!(field, "status");
        assert_eq!(
            new_value.as_deref(),
            Some("current"),
            "the event must record the new status"
        );
        assert!(
            matches!(old_value.as_deref(), Some("created") | Some("staged")),
            "the event must record the REAL pre-flip status, not a guess — got {old_value:?}"
        );
    }

    /// Migration 006 / issue #25: `plan` is the only writer of
    /// `writes.session_dir`, and every row it inserts must carry the frozen
    /// staging directory — without it a restarted process has no way back to
    /// the materialized zones, and the session is abortable but not
    /// resumable.
    #[test]
    fn plan_records_the_session_dir_on_every_writes_row() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let expected = f.built.session_dir.to_string_lossy().to_string();

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        let recorded: Vec<Option<String>> = f
            .conn
            .prepare("SELECT session_dir FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].as_deref(), Some(expected.as_str()));
    }

    // --- behavior 2: injected hash mismatch mid-execute -------------------

    #[test]
    fn hash_mismatch_mid_execute_aborts_unsealed_with_no_seal_marker_written() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let seal_position = f
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("fixture layout always has a seal marker");

        // validate + plan while the staged slice is still good (this is the
        // TOCTOU window tri-layer L2 exists to close: the file rots AFTER
        // validate/plan, not before — corrupting it before validate would
        // just make validate itself reject it, never reaching execute).
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        // Corrupt one staged slice's on-disk bytes now, after plan.
        let slice_path = f.units[0].slices[0].staging_path.clone();
        let mut bytes = std::fs::read(&slice_path).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&slice_path, bytes).unwrap();
        let corrupted_slice_id = f.units[0].slices[0].slice_id;

        let outcome = planned
            .execute(&f.conn, &mut store)
            .expect("execute should not hard-error on a hash mismatch — it's a clean abort");

        let aborted = match outcome {
            ExecuteOutcome::Aborted(a) => a,
            ExecuteOutcome::Ready(_) => panic!("expected Aborted on a hash mismatch, got Ready"),
            ExecuteOutcome::Interrupted(_) => {
                panic!("expected Aborted on a hash mismatch, got Interrupted")
            }
        };
        assert_eq!(aborted.volume_id, f.volume_id);
        // Issue #357: the abort reason reaches the operator in words — the
        // recorded hash itself, not Rust's `{:?}` of an Option
        // (`expected Some("ab12…")`).
        assert!(
            aborted.reason.starts_with("hash mismatch at position ")
                && aborted.reason.contains(", got "),
            "{}",
            aborted.reason
        );
        // The first sentence is the hashes; what follows names the slice
        // (W3, ADR-0012 item 347 Q18), its unit quoted.
        let hashes = aborted.reason.split(". ").next().unwrap();
        assert!(
            !aborted.reason.contains("Some(") && !hashes.contains('"'),
            "no Debug rendering of the recorded hash: {}",
            aborted.reason
        );

        // The tape stays UNSEALED: no seal marker was ever written, because
        // seal() was never called (sacred invariant 1 — only seal() can
        // produce that entry, and this abort happens well before it).
        assert!(
            store.files.len() <= seal_position,
            "MemStore must not contain a seal marker entry after an aborted execute; \
             files.len()={}, seal position={seal_position}",
            store.files.len(),
        );

        // writes rows: 'aborted', never 'completed'.
        let write_statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(write_statuses, vec!["aborted".to_string()]);

        // volumes.status must NOT be 'sealed' — the tape stays unsealed.
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(volume_status, "sealed");

        // The specific corrupted slice's cursor row reflects the failure,
        // not a false 'written'.
        let wp_status: String = f
            .conn
            .query_row(
                "SELECT status FROM write_positions WHERE stage_slice_id = ?1",
                params![corrupted_slice_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wp_status, "failed");
    }

    /// Flip the first byte of a file in place — same size, different bytes.
    fn rot_in_place(path: &Path) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(path, bytes).unwrap();
    }

    // --- ADR-0012 2026-09-30 (later): the pre-write full hash is off by default

    /// The default L1 reads no slice bytes: a staged slice that rotted
    /// BEFORE validate (same size) passes it, and L2 — the inline re-hash of
    /// the bytes streamed to the store — is what catches it: a clean abort
    /// with the hash-mismatch reason, and no seal marker.
    #[test]
    fn default_validate_passes_same_size_rot_and_l2_aborts_it_unsealed() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let seal_position = f
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::SealMarker))
            .unwrap();
        rot_in_place(&f.units[0].slices[0].staging_path);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .expect("size-only L1 must not read the slice, so same-size rot passes it");
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let aborted = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Aborted(a) => a,
            ExecuteOutcome::Ready(_) => panic!("L2 must abort on the rotted slice, got Ready"),
            ExecuteOutcome::Interrupted(_) => panic!("expected Aborted, got Interrupted"),
        };
        assert!(
            aborted.reason.starts_with("hash mismatch at position "),
            "{}",
            aborted.reason
        );
        assert!(
            store.files.len() <= seal_position,
            "no seal marker after an L2 abort: files.len()={}, seal position={seal_position}",
            store.files.len()
        );
        let statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(statuses, vec!["aborted".to_string()]);
    }

    /// `--prewrite-hash`: the same rot is refused by validate itself, before
    /// the store sees a single write.
    #[test]
    fn prewrite_hash_refuses_same_size_rot_before_any_tape_io() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        rot_in_place(&f.units[0].slices[0].staging_path);

        let errs = match f
            .built
            .into_validated(&f.keys, SliceCheck::FullHash, &mut store)
        {
            Err(errs) => errs,
            Ok(_) => panic!("the full pre-write hash must refuse a rotted slice"),
        };
        assert!(
            errs.iter()
                .any(|e| matches!(e, LayoutError::SliceChecksumMismatch { .. })),
            "{errs:?}"
        );
        assert!(store.files.is_empty(), "nothing written to the store");
    }

    /// W13 (review round 1, ADR-0012 item 347 Q14): the resume's own
    /// refusals name the volume by its label, as every other write message
    /// does, and the commands they suggest carry it, so a pasted command
    /// parses. The missing-session-directory refusal names `volume abort`
    /// of the label, not a hand edit of `writes` rows or a migration a 2.x
    /// catalog cannot predate (`plan` always records the directory).
    #[test]
    fn resume_refusals_name_the_volume_by_its_label() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        let frozen = interrupted
            .built
            .layout
            .entries
            .iter()
            .find_map(|e| match (&e.kind, &e.source) {
                (ZoneKind::SystemGuide, ContentSource::Materialized(p)) => Some(p.clone()),
                _ => None,
            })
            .expect("fixture materializes the system guide");
        rot_in_place(&frozen);
        let msg = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::Size,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a tampered frozen zone must fail resume's revalidation"),
        };
        assert!(msg.contains("revalidation failed"), "{msg}");
        assert!(
            msg.contains("run `tapectl volume resume SESSTEST` again"),
            "{msg}"
        );
        assert!(msg.contains("`tapectl volume abort SESSTEST`"), "{msg}");

        let load_refusal = || match InterruptedSession::rehydrate(&f.conn, f.volume_id) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("the session must be refused"),
        };
        f.conn
            .execute(
                "UPDATE writes SET session_dir = '/nonexistent/tapectl-w13-session'
                 WHERE volume_id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let msg = load_refusal();
        assert!(
            msg.starts_with("volume \"SESSTEST\": cannot read the frozen layout"),
            "{msg}"
        );
        f.conn
            .execute(
                "UPDATE writes SET session_dir = NULL WHERE volume_id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let msg = load_refusal();
        assert!(msg.starts_with("volume \"SESSTEST\": "), "{msg}");
        assert!(msg.contains("no recorded session directory"), "{msg}");
        assert!(msg.contains("`tapectl volume abort SESSTEST`"), "{msg}");
        assert!(!msg.contains("migration"), "{msg}");
        assert!(!msg.contains("mark its `writes` rows"), "{msg}");

        // An `interrupted` session can have its seal recorded (#280: an
        // Inconclusive confirm). After its abort the volume is never written
        // again (ADR-0003), so the refusal names the abort alone, whose own
        // texts name the way on by the seal.
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let msg = load_refusal();
        assert!(msg.contains("`tapectl volume abort SESSTEST`"), "{msg}");
        assert!(!msg.contains("volume write"), "{msg}");
    }

    /// Resume without `--prewrite-hash` still re-hashes the frozen generated
    /// zones byte-identical (only the staged-slice full hash is optional):
    /// a tampered materialized zone is refused before anything is written.
    #[test]
    fn resume_without_prewrite_hash_still_refuses_a_tampered_frozen_zone() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        let frozen = interrupted
            .built
            .layout
            .entries
            .iter()
            .find_map(|e| match (&e.kind, &e.source) {
                (ZoneKind::SystemGuide, ContentSource::Materialized(p)) => Some(p.clone()),
                _ => None,
            })
            .expect("fixture materializes the system guide");
        rot_in_place(&frozen);

        let msg = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::Size,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a tampered frozen zone must fail resume's revalidation"),
        };
        assert!(msg.contains("revalidation failed"), "{msg}");
        assert!(msg.contains("hash mismatch"), "{msg}");
        assert!(
            store.files.is_empty(),
            "nothing written: {}",
            store.files.len()
        );
    }

    /// Resume without `--prewrite-hash`: a slice that rotted in staging while
    /// the session was interrupted passes revalidation and L2 aborts the
    /// resumed execute cleanly — the same net as a fresh write.
    #[test]
    fn resume_without_prewrite_hash_lets_l2_abort_a_slice_that_rotted_meanwhile() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        rot_in_place(&f.units[0].slices[0].staging_path);

        match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Aborted(a) => assert!(
                a.reason.starts_with("hash mismatch at position "),
                "{}",
                a.reason
            ),
            _ => panic!("expected the resumed execute to abort on L2"),
        }
    }

    /// Resume with `--prewrite-hash`: the same rot is refused at
    /// revalidation, before any write.
    #[test]
    fn resume_with_prewrite_hash_refuses_a_slice_that_rotted_meanwhile() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        rot_in_place(&f.units[0].slices[0].staging_path);

        let msg = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::FullHash,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("the full pre-write hash must refuse the rotted slice"),
        };
        assert!(msg.contains("revalidation failed"), "{msg}");
        assert!(msg.contains("checksum mismatch"), "{msg}");
        assert!(
            store.files.is_empty(),
            "nothing written: {}",
            store.files.len()
        );
    }

    /// #404's follow-up: a signal during resume's `--prewrite-hash` stops
    /// the revalidation as a stop (`TapectlError::Interrupted`, "run the
    /// resume again"), not as a revalidation failure telling the operator
    /// to fix a cause or abort. Before, it was `Other("revalidation
    /// failed … Causes: …")`.
    #[test]
    fn a_signal_during_resume_revalidation_is_a_stop_not_a_failure() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        let written = store.files.len();

        crate::signal::interrupt_this_thread(true);
        let r =
            interrupted
                .resume_checking(&f.conn, &f.keys, SliceCheck::FullHash, &mut store, || false);
        crate::signal::interrupt_this_thread(false);
        match r {
            Err(TapectlError::Interrupted(at)) => {
                assert!(
                    at.contains("full hash of the staged slices stopped"),
                    "{at}"
                );
                assert!(at.contains("volume resume SESSTEST"), "{at}");
            }
            Err(other) => panic!("a stop, not a failure: {other}"),
            Ok(_) => panic!("the signal must stop the revalidation"),
        }
        assert_eq!(store.files.len(), written, "nothing more written");
        let states: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !states.is_empty() && states.iter().all(|s| s == "interrupted"),
            "the session keeps its state: {states:?}"
        );
    }

    // --- behavior 3: ENOSPC mid-execute cleanly aborts (same as mismatch) -

    #[test]
    fn enospc_mid_execute_aborts_unsealed_same_as_hash_mismatch() {
        let f = make_fixture();
        // A budget that lets a few entries land, then fails — MemStore has
        // no other way to simulate a full medium
        // (`MemStore::with_enospc_after`'s own doc comment).
        let mut store = MemStore::new(BS as usize).with_enospc_after(2 * BS);
        let seal_position = f
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("fixture layout always has a seal marker");

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        let outcome = planned.execute(&f.conn, &mut store).expect(
            "execute should not hard-error on ENOSPC — it's a clean abort, same as a hash mismatch",
        );

        let aborted = match outcome {
            ExecuteOutcome::Aborted(a) => a,
            ExecuteOutcome::Ready(_) => panic!("expected Aborted on ENOSPC, got Ready"),
            ExecuteOutcome::Interrupted(_) => {
                panic!("expected Aborted on ENOSPC, got Interrupted")
            }
        };
        assert_eq!(aborted.volume_id, f.volume_id);

        // Same clean-abort shape as the hash-mismatch behavior: unsealed
        // (no seal marker reached), writes 'aborted', volume not 'sealed'.
        assert!(
            store.files.len() <= seal_position,
            "MemStore must not contain a seal marker entry after an ENOSPC abort; \
             files.len()={}, seal position={seal_position}",
            store.files.len(),
        );

        let write_statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(write_statuses, vec!["aborted".to_string()]);

        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(volume_status, "sealed");
    }

    /// Issue #416 item 13: the same clean abort through the real
    /// `TapeStore` over a tape that runs out the way st reports it — the
    /// drive's ENOSPC from `write_stream` at the first slice's first block
    /// — not MemStore's budget check above the device layer. No real
    /// medium has run this path. (`FakeTape`'s own test covers a medium
    /// that ends partway into a file.)
    #[test]
    fn enospc_from_the_drive_at_a_slice_aborts_unsealed() {
        use crate::tape::fake::{FakeTape, Op};
        let f = make_fixture();
        let entries = &f.built.layout.entries;
        let first_slice = entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("the fixture has a slice");
        let seal_position = entries.len() - 1;
        let before: u64 = entries[..first_slice]
            .iter()
            .map(|e| e.on_tape_bytes(BS).unwrap())
            .sum();
        let fake = FakeTape::with_files(Vec::new(), BS as usize);
        fake.state().capacity = Some(before);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let outcome = planned
            .execute(&f.conn, &mut store)
            .expect("a full medium is a clean abort, not a hard error");
        assert!(
            matches!(outcome, ExecuteOutcome::Aborted(_)),
            "expected Aborted"
        );

        let s = fake.state();
        assert_eq!(
            s.files.len(),
            first_slice,
            "everything before the slice, and nothing of it"
        );
        assert!(
            s.ops.contains(&Op::Write(first_slice as u32)),
            "the slice's write reached the drive: {:?}",
            s.ops
        );
        assert!(
            !s.ops.contains(&Op::Write(seal_position as u32)),
            "no seal marker is written: {:?}",
            s.ops
        );
        drop(s);
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["aborted"]);
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(volume_status, "sealed");
    }

    // --- issue #401: an abandoned attempt never blocks the next one ---

    fn statuses_on(conn: &Connection, volume_id: i64) -> Vec<String> {
        conn.prepare("SELECT status FROM writes WHERE volume_id = ?1 ORDER BY id")
            .unwrap()
            .query_map(params![volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// What a second attempt needs from a [`Fixture`] whose `built` the
    /// first attempt consumed.
    #[derive(Clone, Copy)]
    struct Retry<'a> {
        conn: &'a Connection,
        keys: &'a KeyAvailability,
        units: &'a [BuildUnit],
        volume_id: i64,
    }

    /// Field by field, so it works on a fixture whose `built` is gone.
    macro_rules! retry_of {
        ($f:expr) => {
            Retry {
                conn: &$f.conn,
                keys: &$f.keys,
                units: &$f.units,
                volume_id: $f.volume_id,
            }
        };
    }

    /// Run a fresh session for `built` to its end over `store` and say how
    /// it ended — Sealed must be what a retry reaches.
    fn run_to_sealed(f: Retry<'_>, built: BuiltLayout, store: &mut MemStore) -> SealedSession {
        let planned = built
            .into_validated(f.keys, SliceCheck::Size, store)
            .unwrap_or_else(|e| panic!("validate: {e:?}"))
            .plan(f.conn, f.volume_id, f.units)
            .expect("issue #401: a new attempt plans on the same volume");
        let ready = match planned.execute(f.conn, store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("the retry's execute did not reach Ready"),
        };
        match ready
            .seal(store)
            .unwrap()
            .confirm(f.conn, store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(s) => s,
            _ => panic!("the retry did not seal"),
        }
    }

    /// Issue #401: after an END OF TAPE abort, the same volume is written
    /// again from the beginning and seals. The old attempt's rows used to
    /// make that second `plan` fail on `writes`' `UNIQUE(stage_set_id,
    /// volume_id)`, wedging the label. The superseded rows are gone, the
    /// event says which went, and the old attempt's session directory is
    /// removed with them.
    #[test]
    fn an_enospc_abort_is_written_again_on_the_same_volume_and_seals() {
        let f = make_fixture();
        let first_dir = f.built.session_dir.clone();
        let (second, _second_dir) = f.rebuild();
        let mut short = MemStore::new(BS as usize).with_enospc_after(2 * BS);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut short)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        assert!(matches!(
            planned.execute(&f.conn, &mut short).unwrap(),
            ExecuteOutcome::Aborted(_)
        ));
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["aborted"]);
        assert!(
            first_dir.is_dir(),
            "positive control: the first attempt's dir exists"
        );

        // The same cartridge reloaded: what the first attempt left on it,
        // without the simulated end of tape.
        let mut store = MemStore::new(BS as usize);
        store.files = short.files.clone();
        store.syncs = short.syncs.clone();
        store.reposition_for_resume(0).unwrap();
        // Review 15 B1-3: what the abandoned attempt recorded of Logical
        // Block Protection is not merged into the new session's record.
        f.conn
            .execute(
                "UPDATE volumes SET write_lbp = 'mixed', write_lbp_note = 'planted' WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        run_to_sealed(retry_of!(f), second, &mut store);
        let (lbp, note): (Option<String>, Option<String>) = f
            .conn
            .query_row(
                "SELECT write_lbp, write_lbp_note FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_ne!(lbp.as_deref(), Some("mixed"), "{note:?}");
        assert_ne!(note.as_deref(), Some("planted"));

        assert_eq!(
            statuses_on(&f.conn, f.volume_id),
            vec!["completed"],
            "the aborted attempt's row was superseded, not left beside the new one"
        );
        let orphan_positions: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions
                 WHERE write_id NOT IN (SELECT id FROM writes)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_positions, 0);
        let detail: String = f
            .conn
            .query_row(
                "SELECT details FROM events WHERE action = 'write_session_superseded'
                 AND entity_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .expect("the supersession is recorded");
        assert!(detail.contains("aborted"), "{detail}");
        assert!(
            !first_dir.exists(),
            "the superseded attempt's session dir is removed: {}",
            first_dir.display()
        );
    }

    /// Issue #401: after a tri-layer L2 abort (a staged slice rotted after
    /// plan), the slice is put right and the same volume is written again
    /// from the beginning — the troubleshooting guide's recipe.
    #[test]
    fn an_l2_abort_is_written_again_on_the_same_volume_once_the_slice_is_good() {
        let f = make_fixture();
        let (second, _second_dir) = f.rebuild();
        let mut store = MemStore::new(BS as usize);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let slice_path = f.units[0].slices[0].staging_path.clone();
        let good = std::fs::read(&slice_path).unwrap();
        rot_in_place(&slice_path);
        assert!(matches!(
            planned.execute(&f.conn, &mut store).unwrap(),
            ExecuteOutcome::Aborted(_)
        ));
        std::fs::write(&slice_path, &good).unwrap();

        store.reposition_for_resume(0).unwrap();
        run_to_sealed(retry_of!(f), second, &mut store);
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["completed"]);
    }

    /// Issue #401: a session killed between plan and execute leaves
    /// `planned` rows; `volume abort` turns them `aborted`, and the next
    /// attempt plans and seals — what `volume resume`'s refusal tells the
    /// operator to do.
    #[test]
    fn a_plan_cleared_by_volume_abort_does_not_block_the_next_attempt() {
        let f = make_fixture();
        let (second, _second_dir) = f.rebuild();
        let mut store = MemStore::new(BS as usize);
        let _planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        // The kill, then `volume abort`'s own UPDATE.
        f.conn
            .execute(
                "UPDATE writes SET status = 'aborted' WHERE volume_id = ?1",
                params![f.volume_id],
            )
            .unwrap();

        run_to_sealed(retry_of!(f), second, &mut store);
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["completed"]);
    }

    /// Issue #401: `plan` is one transaction. A failure after the first
    /// `writes` row used to leave it `planned`, and that stray row then
    /// refused every later `volume write` as an unresolved session.
    #[test]
    fn a_plan_that_fails_partway_leaves_no_rows() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        // A unit that owns none of the Layout's slices: the first INSERT
        // lands, then the position loop fails.
        let mut unit = f.units[0].clone();
        unit.slices.clear();
        let err = match validated.plan(&f.conn, f.volume_id, &[unit]) {
            Ok(_) => panic!("plan must fail when no unit owns a slice"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("owns staged slice"), "{err}");
        let rows: i64 = f
            .conn
            .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "a failed plan leaves no `writes` row behind");
    }

    /// Issue #401's limit: a volume whose seal is recorded keeps its
    /// `aborted` rows — they are the session `volume resume` may adopt for
    /// re-confirmation (ADR-0012 2026-09-23) — so `plan` touches nothing and
    /// still fails on the constraint, as `volume write` refuses such a
    /// volume long before it would get here.
    #[test]
    fn a_volume_whose_seal_is_recorded_keeps_its_aborted_rows() {
        let f = make_fixture();
        let (second, _second_dir) = f.rebuild();
        let mut store = MemStore::new(BS as usize).with_enospc_after(2 * BS);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let _ = planned.execute(&f.conn, &mut store).unwrap();
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let mut fresh = MemStore::new(BS as usize);
        let result = second
            .into_validated(&f.keys, SliceCheck::Size, &mut fresh)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units);
        assert!(result.is_err(), "a sealed volume is never planned over");
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["aborted"]);
    }

    // --- behavior 4: SIGINT between entries -> Interrupted + resumable ---

    #[test]
    fn sigint_between_entries_interrupts_and_resume_completes_the_session() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        // The fixture's content entries (seal excluded) are, in order:
        // id_thunk, guide, restore_sh, front_index, tenant_envelope,
        // operator_envelope, operator_envelope_backup,
        // tenant_envelope_backup, slice_1, slice_2 — 10 entries, slice_1 at
        // index 8. Fire "interrupted" starting on the 10th check (0-indexed
        // call count >= 9), i.e. AFTER slice_1 (index 8) has been fully
        // processed but BEFORE slice_2 (index 9) is even opened — exercising
        // the two-case cursor rule's more interesting branch (>=1 slice
        // written) rather than the zero-slices/BOT case.
        let calls = AtomicU32::new(0);
        let is_interrupted = move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            n >= 9
        };

        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, is_interrupted)
            .expect("execute_checking should not error on a clean interruption")
        {
            ExecuteOutcome::Interrupted(i) => i,
            ExecuteOutcome::Ready(_) => panic!("expected Interrupted, got Ready"),
            ExecuteOutcome::Aborted(a) => panic!("expected Interrupted, got Aborted: {}", a.reason),
        };

        // DB state right after interruption: writes 'interrupted', slice_1
        // recorded 'written', slice_2 still 'pending' (never touched).
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "interrupted");

        let slice_1_id = f.units[0].slices[0].slice_id;
        let slice_2_id = f.units[0].slices[1].slice_id;
        let slice_1_status: String = f
            .conn
            .query_row(
                "SELECT status FROM write_positions WHERE stage_slice_id = ?1",
                params![slice_1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(slice_1_status, "written");
        let slice_2_status: String = f
            .conn
            .query_row(
                "SELECT status FROM write_positions WHERE stage_slice_id = ?1",
                params![slice_2_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(slice_2_status, "pending");

        // The store itself only has the 9 entries written before the
        // interruption fired (id_thunk..slice_1), definitely no seal marker.
        assert_eq!(store.files.len(), 9);

        // --- Resume, with a predicate that never interrupts ---
        let ready = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume_checking should not error")
        {
            ResumeOutcome::Ready(r) => r,
            _ => {
                panic!("expected Ready after a clean resume to completion, got a different outcome")
            }
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");
        let outcome = sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not error");
        match outcome {
            ConfirmOutcome::Sealed(_) => {}
            ConfirmOutcome::Quarantined(_) => panic!("expected Sealed after a completed resume"),
            ConfirmOutcome::Inconclusive(inc) => panic!(
                "expected Sealed after a completed resume, got Inconclusive: {:?}",
                inc.evidence.mismatches
            ),
        }

        // Final DB state matches the ordinary happy path exactly.
        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume_status, "sealed");
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "completed");
        let written_positions: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions WHERE status = 'written'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(written_positions, 2, "both slices written after resume");
    }

    /// A fresh session of a fixture's `built`, interrupted between entries
    /// after slice_1 — the SIGINT test's shape: 9 files recorded (id_thunk
    /// .. slice_1), slice_1 `written`, slice_2 `pending`, rows
    /// `interrupted`. For the resume tests below.
    fn interrupt_after_first_slice(
        built: BuiltLayout,
        conn: &Connection,
        keys: &KeyAvailability,
        units: &[BuildUnit],
        volume_id: i64,
    ) -> (InterruptedSession, MemStore) {
        let mut store = MemStore::new(BS as usize);
        let planned = built
            .into_validated(keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(conn, volume_id, units)
            .unwrap();
        let calls = AtomicU32::new(0);
        let is_interrupted = move || calls.fetch_add(1, Ordering::SeqCst) >= 9;
        match planned
            .execute_checking(conn, &mut store, is_interrupted)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => {
                assert_eq!(store.files.len(), 9);
                (i, store)
            }
            _ => panic!("expected Interrupted"),
        }
    }

    /// Issue #400: resume over a tape whose File 0 read fails and which is
    /// NOT provably blank — here the session's own tape, eight files
    /// recorded, File 0 unreadable as a drive needing cleaning makes it.
    /// The read error used to count as a blank tape (`ContactOutcome::Blank`),
    /// which is consent to write: resume repositioned and wrote on. Now it
    /// refuses, writes nothing, and leaves the session `interrupted`.
    #[test]
    fn resume_refuses_an_unreadable_file_zero_on_a_tape_not_provably_blank() {
        use crate::tape::fake::{FakeTape, Op};
        let f = make_fixture();
        let (interrupted, mem) =
            interrupt_after_first_slice(f.built, &f.conn, &f.keys, &f.units, f.volume_id);
        let fake = FakeTape::with_files(mem.files.clone(), BS as usize);
        fake.state().unreadable.push(0);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();

        let err = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::Size,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("resume must refuse an unreadable File 0 on a recorded tape"),
        };
        assert!(err.contains("could not be read"), "{err}");
        assert!(
            !fake.ops().iter().any(|op| matches!(op, Op::Write(_))),
            "nothing written: {:?}",
            fake.ops()
        );
        assert_eq!(
            fake.state().files.len(),
            9,
            "the tape is as the session left it"
        );
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["interrupted"]);
    }

    /// Issue #403: the catalog recorded slice_1 `written` (9 files), but
    /// the tape holds 8 — the immediate filemark after slice_1 was still in
    /// the drive's buffer when the power went. Resume used to rewind and
    /// space 9 filemarks blind, fail at end of data, and leave abort and a
    /// full rewrite as the only exit. Now it resumes from the medium's 8,
    /// sets slice_1 back to `pending`, writes it again, and seals.
    #[test]
    fn resume_continues_from_the_medium_when_the_tape_is_behind_the_catalog() {
        use crate::tape::fake::FakeTape;
        let f = make_fixture();
        let (interrupted, mem) =
            interrupt_after_first_slice(f.built, &f.conn, &f.keys, &f.units, f.volume_id);
        let mut files = mem.files.clone();
        files.pop(); // slice_1 never reached the tape
        let fake = FakeTape::with_files(files, BS as usize);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();

        let ready = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume continues from what the tape holds")
        {
            ResumeOutcome::Ready(r) => r,
            _ => panic!("expected Ready"),
        };
        match ready
            .seal(&mut store)
            .unwrap()
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(_) => {}
            ConfirmOutcome::Inconclusive(i) => panic!("inconclusive: {:?}", i.evidence.mismatches),
            ConfirmOutcome::Quarantined(q) => panic!("quarantined: {:?}", q.reason),
        }
        assert_eq!(
            fake.state().files.len(),
            11,
            "10 content files and the seal"
        );
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["completed"]);
        let written: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions WHERE status = 'written'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(written, 2);
    }

    /// Issue #403: a resume that re-enters confirm on a tape sealed by this
    /// session locates the seal ONCE. It used to read the seal position at
    /// the tape's own pointer, again at the caller's identical position,
    /// again in `resume_reconfirm_eligible`, and again at the start of the
    /// chain walk — four long locates to the end of the tape.
    #[test]
    fn a_reconfirming_resume_reads_the_seal_position_once() {
        use crate::tape::fake::{FakeTape, Op};
        let f = make_fixture();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .unwrap()
            .position as u32;
        let mut mem = MemStore::new(BS as usize);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut mem)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let ready = match planned.execute(&f.conn, &mut mem).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready"),
        };
        // Sealed, then the process died before confirm.
        let _ = ready.seal(&mut mem).unwrap();
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        f.conn
            .execute(
                "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("the interrupted session rehydrates");

        let fake = FakeTape::with_files(mem.files.clone(), BS as usize);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        fake.clear_ops();
        let pending = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Confirming(p) => p,
            _ => panic!("expected Confirming"),
        };
        match pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(_) => {}
            _ => panic!("expected Sealed"),
        }
        let seal_reads = fake
            .ops()
            .iter()
            .filter(|op| matches!(op, Op::Read(p) | Op::ReadHead(p) if *p == seal_pos))
            .count();
        assert_eq!(seal_reads, 1, "ops: {:?}", fake.ops());
    }

    /// Issue #400 at the contact check itself, through the real
    /// `TapeStore`: File 0 unreadable on a recorded tape is
    /// `FileZeroUnreadable` — it used to be `Blank`.
    #[test]
    fn check_tape_contact_an_unreadable_file_zero_on_a_recorded_tape_is_not_blank() {
        use crate::tape::fake::FakeTape;
        let fake = FakeTape::with_files(vec![vec![7u8; BS as usize]; 3], BS as usize);
        fake.state().unreadable.push(0);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        match check_tape_contact(&mut store, "L", "U", None) {
            ContactOutcome::FileZeroUnreadable { error } => {
                assert!(error.contains("Input/output error"), "{error}")
            }
            other => panic!("expected FileZeroUnreadable, got {other:?}"),
        }
    }

    /// The positive control: a blank tape — end of data at BOT, so st fails
    /// the File 0 read with EIO and a forward space with BLANK CHECK at file
    /// 0 — is `Blank`, through the same real `TapeStore` probe.
    #[test]
    fn check_tape_contact_a_blank_tape_is_proved_blank_by_the_medium() {
        use crate::tape::fake::FakeTape;
        let fake = FakeTape::with_files(Vec::new(), BS as usize);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert_eq!(
            check_tape_contact(&mut store, "L", "U", Some(9)),
            ContactOutcome::Blank
        );
    }

    /// Issue #400, bounded reads: a File 0 far larger than any ID thunk (the
    /// fill script leaves 2.5 TB of it) is read no further than
    /// `SMALL_FILE_CAP` and refused as not an ID thunk. It used to be read
    /// whole into a `Vec`.
    #[test]
    fn check_tape_contact_reads_an_oversized_file_zero_no_further_than_the_cap() {
        use crate::tape::fake::FakeTape;
        let cap = crate::store::SMALL_FILE_CAP as usize;
        let big = vec![b'x'; cap + 8 * BS as usize];
        let fake = FakeTape::with_files(vec![big], BS as usize);
        let mut store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
        assert_eq!(
            check_tape_contact(&mut store, "L", "U", None),
            ContactOutcome::IdentityMismatch { found: None }
        );
        let read = fake.state().bytes_read;
        assert!(
            read <= (cap + BS as usize) as u64,
            "read {read} bytes of a {}-byte File 0",
            cap + 8 * BS as usize
        );
    }

    /// Bonus coverage beyond the four required TDD behaviors: the two-case
    /// cursor rule's OTHER branch. The SIGINT test above exercises ">=1
    /// slice written -> reposition"; this exercises "zero slices written ->
    /// restart from BOT" by interrupting before even the first entry lands.
    /// Not written test-first (the same `resume_checking` implementation
    /// cycle 4 built already covers this branch), but still a real
    /// assertion of `docs/design/layout-session.md`'s cursor rule, not a
    /// change to it.
    #[test]
    fn resume_after_interrupt_before_any_entry_restarts_from_bot() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        // Interrupt on the very first check, before entry 0 (id_thunk) is
        // even opened.
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        assert_eq!(store.files.len(), 0, "nothing written before interruption");

        let written_slices = count_written_slices(&f.conn, &interrupted.write_ids).unwrap();
        assert_eq!(written_slices, 0);

        let ready = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Ready(r) => r,
            _ => panic!("expected Ready after resuming from BOT"),
        };
        let sealed_pending = ready.seal(&mut store).unwrap();
        match sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(_) => {}
            ConfirmOutcome::Quarantined(_) => panic!("expected Sealed"),
            ConfirmOutcome::Inconclusive(inc) => {
                panic!(
                    "expected Sealed, got Inconclusive: {:?}",
                    inc.evidence.mismatches
                )
            }
        }

        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume_status, "sealed");
    }

    /// ADR-0012's 2026-09-21 amendment ("`volume resume` re-confirms a tape
    /// that is already sealed", issues #260/#267) — this test PINS THE
    /// OPPOSITE of what it used to. Before that amendment,
    /// `resume_checking` quarantined ANY already-sealed tape unconditionally
    /// (see the superseded doc below, kept for context). Now: File 0's
    /// identity matches AND the tape's own recorded seal pointer agrees with
    /// this session's own Layout — the exact state `seal()` legitimately
    /// leaves behind when confirm crashes or returns `Inconclusive` — so
    /// resume must re-enter confirm (`ResumeOutcome::Confirming`), not
    /// quarantine. `resume_quarantines_a_foreign_tape_that_happens_to_be_sealed`
    /// below is this test's necessary twin: it proves a tape that merely
    /// LOOKS sealed but fails the identity condition still quarantines
    /// exactly as before — the guarantee narrowed from "any sealed tape" to
    /// "any sealed tape that fails one of the three conditions", it was not
    /// dropped.
    ///
    /// Original (now-superseded) rationale, kept because the physical
    /// scenario it describes is still exactly what this test sets up:
    /// layout-session.md's Resume rule: "The absent seal marker confirms the
    /// tape is legitimately unsealed (safe to resume, not an append to a
    /// sealed volume)." The live path: seal() writes the marker, confirm
    /// crashes (or ends `Inconclusive`), then `recover_orphaned_sessions`
    /// sweeps the `in_progress` row to `interrupted` (resumable) and resume
    /// is handed an already-sealed tape. The File-0 identity check ALONE
    /// cannot tell this apart from a genuinely divergent tape — the identity
    /// matches either way — which is exactly why `resume_reconfirm_eligible`
    /// checks the seal POSITION too, against the tape's own File-0 pointer,
    /// never a guess.
    #[test]
    fn resume_reenters_confirm_when_already_sealed_tape_matches_this_sessions_layout() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let label = f.built.layout.label.clone();
        let uuid = f.built.layout.volume_uuid.clone();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        // Put a real, parseable seal marker at the tape's seal position — the
        // state a crash-after-seal leaves behind. Everything up to it is
        // whatever the interrupted execute wrote (or nothing), which is
        // exactly what the sweep would hand back.
        let seal_bytes = fixture_seal("SESSTEST", seal_pos, "deadbeef");
        let mut padded = seal_bytes;
        padded.resize(BS as usize, 0);
        if store.files.len() <= seal_pos as usize {
            store.files.resize(seal_pos as usize + 1, Vec::new());
            store.syncs.resize(seal_pos as usize + 1, false);
        }
        store.files[seal_pos as usize] = padded;

        // File 0 must carry the CORRECT identity: this is the same tape, so
        // the identity check legitimately passes. That is the whole point —
        // only the seal marker can distinguish "crashed mid-write" from
        // "already finished", and this test would pass vacuously if the
        // identity check fired instead.
        let thunk = layout::generate_file0(&layout::File0Params {
            label: &label,
            uuid: &uuid,
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: seal_pos as i32 + 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        });
        let mut thunk_padded = thunk.into_bytes();
        thunk_padded.resize(BS as usize, 0);
        store.files[0] = thunk_padded;

        match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error on a matching already-sealed tape")
        {
            ResumeOutcome::Confirming(_) => {}
            ResumeOutcome::Quarantined(q) => panic!(
                "ADR-0012's 2026-09-21 amendment: a sealed tape whose identity AND seal \
                 position match this session's own Layout must re-enter confirm, not \
                 quarantine. Got Quarantined: {:?}",
                q.reason
            ),
            ResumeOutcome::Ready(_) => panic!("expected Confirming, got Ready"),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => {
                panic!("expected Confirming, got Aborted: {}", a.reason)
            }
        };

        // Neither `status` nor `observed_condition` is touched by taking the
        // `Confirming` branch — nothing was learned yet (confirm has not run
        // again), so nothing is asserted about the medium.
        let (status, condition): (String, String) = f
            .conn
            .query_row(
                "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            status, "initialized",
            "resume's Confirming arm must never touch status"
        );
        assert_eq!(
            condition, "ok",
            "resume's Confirming arm must not write observed_condition — nothing was \
             re-verified yet"
        );

        // `writes` rows are untouched by this arm too (still whatever the
        // earlier interrupted execute left them at) — only a completed
        // `confirm()` call moves them again.
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "interrupted");
    }

    /// The necessary twin of the test above: a tape that merely LOOKS
    /// sealed — `check_tape_contact` reports the exact same
    /// `ContactOutcome::AlreadySealed` shape (issue #208: its seal probe
    /// runs "whether or not the identity matched") — but is a genuinely
    /// FOREIGN, unrelated tape must still quarantine. Proves condition 1
    /// (identity match) is load-bearing on the `resume_checking` path, not
    /// just on `check_tape_contact`'s own unit tests.
    #[test]
    fn resume_quarantines_a_foreign_tape_that_happens_to_be_sealed() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        // A DIFFERENT volume's id thunk and a real seal marker at ITS OWN
        // self-reported position — which happens to equal this session's
        // seal position too, so a position-only check would wrongly let
        // this through. Only the identity check (condition 1) catches it.
        let thunk = layout::generate_file0(&layout::File0Params {
            label: "WRONGVOL",
            uuid: "00000000-0000-0000-0000-000000000000",
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: seal_pos as i32 + 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        });
        let mut thunk_padded = thunk.into_bytes();
        thunk_padded.resize(BS as usize, 0);
        if store.files.is_empty() {
            store.files.push(thunk_padded);
            store.syncs.push(false);
        } else {
            store.files[0] = thunk_padded;
        }

        let seal_bytes = fixture_seal("WRONGVOL", seal_pos, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        if store.files.len() <= seal_pos as usize {
            store.files.resize(seal_pos as usize + 1, Vec::new());
            store.syncs.resize(seal_pos as usize + 1, false);
        }
        store.files[seal_pos as usize] = seal_padded;

        let quarantined = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error on a foreign sealed tape")
        {
            ResumeOutcome::Quarantined(q) => q,
            other => {
                let kind = match other {
                    ResumeOutcome::Ready(_) => "Ready",
                    ResumeOutcome::Interrupted(_) => "Interrupted",
                    ResumeOutcome::Aborted(_) => "Aborted",
                    ResumeOutcome::Confirming(_) => "Confirming",
                    ResumeOutcome::Quarantined(_) => unreachable!(),
                };
                panic!(
                    "expected Quarantined — a foreign sealed tape must never re-enter confirm, \
                     got {kind}"
                )
            }
        };
        match quarantined.reason {
            QuarantineReason::AlreadySealed { seal_position } => {
                assert_eq!(seal_position, seal_pos);
            }
            other => panic!("expected AlreadySealed, got {other:?}"),
        }

        let (status, condition): (String, String) = f
            .conn
            .query_row(
                "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            status, "initialized",
            "the resume writer must never touch status"
        );
        assert_eq!(condition, "quarantined");
    }

    /// #649 P5, at the planned position (ADR-0012 item 345): this session's
    /// own tape — identity and seal pointer match — sealed by a seal this
    /// tapectl must not interpret (a feature it does not know, §1.2 rule 1).
    /// The resume refuses and names the seal's requirement in the readers'
    /// words (`ParsedSeal::refusal`, as raw and rebuild give it): it neither
    /// re-enters confirm (whose chain walk could only end inconclusive) nor
    /// records a `sealed_at`, nor quarantines. Nothing is written.
    #[test]
    fn resume_refuses_a_seal_it_must_not_interpret_at_the_planned_position() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let label = f.built.layout.label.clone();
        let uuid = f.built.layout.volume_uuid.clone();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        let seal = fixture_seal_requiring("SESSTEST", seal_pos, "deadbeef", &["unknown-feature"]);
        let why = format::parse_seal_marker(&String::from_utf8_lossy(&seal))
            .expect("the seal parses, to be refused by name")
            .refusal()
            .expect("this tapectl must not interpret it");
        assert!(why.contains("\"unknown-feature\""), "{why}");
        let mut seal_padded = seal;
        seal_padded.resize(BS as usize, 0);
        if store.files.len() <= seal_pos as usize {
            store.files.resize(seal_pos as usize + 1, Vec::new());
            store.syncs.resize(seal_pos as usize + 1, false);
        }
        store.files[seal_pos as usize] = seal_padded;
        let thunk = layout::generate_file0(&layout::File0Params {
            label: &label,
            uuid: &uuid,
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: seal_pos as i32 + 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        });
        let mut thunk_padded = thunk.into_bytes();
        thunk_padded.resize(BS as usize, 0);
        store.files[0] = thunk_padded;

        let mut store = NoWriteStore(store);
        let err = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::Size,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(ResumeOutcome::Confirming(_)) => {
                panic!("expected the resume to refuse, got Confirming")
            }
            Ok(ResumeOutcome::Quarantined(q)) => {
                panic!(
                    "expected the resume to refuse, got Quarantined: {:?}",
                    q.reason
                )
            }
            Ok(_) => panic!("expected the resume to refuse"),
        };
        assert_eq!(
            err,
            format!("volume resume: {why}. Nothing was written; the session stays `interrupted`."),
            "the readers' words, verbatim, in resume's frame"
        );

        let (status, condition, sealed_at): (String, String, Option<String>) = f
            .conn
            .query_row(
                "SELECT status, observed_condition, sealed_at FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), condition.as_str()), ("initialized", "ok"));
        assert_eq!(sealed_at, None, "a refused seal is never recorded");
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "interrupted", "the session stays resumable");
    }

    /// The other side of #649 P5's boundary (ADR-0012 item 345): the same
    /// seal this tapectl must not interpret, at the planned position, on a
    /// FOREIGN tape (File 0's uuid is not this session's). Condition 1 fails
    /// before the seal is weighed, so the resume quarantines as it always
    /// did; the refusal is only for this session's own tape.
    #[test]
    fn resume_quarantines_a_foreign_tape_whatever_its_seal_requires() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let label = f.built.layout.label.clone();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        let seal = fixture_seal_requiring("SESSTEST", seal_pos, "deadbeef", &["unknown-feature"]);
        assert!(
            format::parse_seal_marker(&String::from_utf8_lossy(&seal))
                .expect("the seal parses")
                .refusal()
                .is_some(),
            "fixture premise: a seal this tapectl must not interpret"
        );
        let mut seal_padded = seal;
        seal_padded.resize(BS as usize, 0);
        put_file(&mut store, seal_pos as usize, seal_padded);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(
                &label,
                "00000000-0000-4000-8000-000000000000",
                seal_pos as i32 + 1,
            ),
        );

        let mut store = NoWriteStore(store);
        match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("a foreign tape quarantines, it does not refuse")
        {
            ResumeOutcome::Quarantined(q) => assert!(
                matches!(
                    q.reason,
                    QuarantineReason::AlreadySealed { seal_position } if seal_position == seal_pos
                ),
                "{:?}",
                q.reason
            ),
            _ => panic!("expected Quarantined"),
        }
        let condition: String = f
            .conn
            .query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(condition, "quarantined");
    }

    /// #649 P4 on the resume path (ADR-0012 item 345): this session's own
    /// tape — File 0's identity matches — but File 0 states a feature this
    /// tapectl does not know (`volume-format-v3.md` §1.2 rule 1), and there
    /// is no seal. Every reader refuses such a File 0 before anything else of
    /// it; the resume, which would go on to write, refuses it too, with
    /// `check_id_thunk_readable`'s words in resume's frame. Nothing is
    /// written (`NoWriteStore`), nothing is recorded, nothing quarantined.
    #[test]
    fn resume_refuses_a_file0_it_must_not_interpret_before_writing() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let label = f.built.layout.label.clone();
        let uuid = f.built.layout.volume_uuid.clone();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };
        assert!(
            store.files.len() <= seal_pos as usize,
            "fixture premise: no seal on the tape"
        );

        // File 0 as this session writes it, its `requires` naming a feature
        // this tapectl does not know (the same length: one block still).
        let thunk = contact_id_thunk_bytes(&label, &uuid, seal_pos as i32 + 1);
        let text = String::from_utf8_lossy(&thunk).into_owned();
        assert!(
            text.contains("requires = [\"mlkem768x25519\"]"),
            "positive control: {text}"
        );
        let text = text.replacen(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-feature\"]",
            1,
        );
        assert_eq!(text.len(), thunk.len());
        put_file(&mut store, 0, text.into_bytes());
        let why = format::check_id_thunk_readable(&String::from_utf8_lossy(&store.files[0]))
            .expect_err("§1.2 rule 1 refuses this File 0")
            .to_string();
        assert!(why.contains("\"future-feature\""), "{why}");
        assert_eq!(
            check_tape_contact(&mut store, &label, &uuid, Some(seal_pos)),
            ContactOutcome::Matches,
            "fixture premise: the contact itself reads this File 0 as a match"
        );

        let mut store = NoWriteStore(store);
        let err = match interrupted.resume_checking(
            &f.conn,
            &f.keys,
            SliceCheck::Size,
            &mut store,
            || false,
        ) {
            Err(e) => e.to_string(),
            Ok(ResumeOutcome::Ready(_)) => {
                panic!("expected the resume to refuse, got Ready: it would write")
            }
            Ok(ResumeOutcome::Confirming(_)) => {
                panic!("expected the resume to refuse, got Confirming")
            }
            Ok(ResumeOutcome::Quarantined(q)) => {
                panic!(
                    "expected the resume to refuse, got Quarantined: {:?}",
                    q.reason
                )
            }
            Ok(_) => panic!("expected the resume to refuse"),
        };
        assert_eq!(
            err,
            format!("volume resume: {why}. Nothing was written; the session stays `interrupted`."),
            "the readers' words, verbatim, in resume's frame"
        );

        let (status, condition, sealed_at): (String, String, Option<String>) = f
            .conn
            .query_row(
                "SELECT status, observed_condition, sealed_at FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), condition.as_str()), ("initialized", "ok"));
        assert_eq!(sealed_at, None);
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "interrupted", "the session stays resumable");
    }

    /// Condition 2 alone failing: File 0's identity matches (condition 1
    /// holds) and its OWN self-reported seal pointer parses as a real seal
    /// marker (condition 3 holds in isolation), but that position DISAGREES
    /// with this session's own Layout. `resume_reconfirm_eligible` must
    /// refuse — a tape whose own map disagrees with what we planned is not
    /// "exactly where we left it".
    #[test]
    fn resume_quarantines_when_the_tapes_own_seal_pointer_disagrees_with_our_layout() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let label = f.built.layout.label.clone();
        let uuid = f.built.layout.volume_uuid.clone();
        let our_seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;
        // A position that genuinely disagrees with our own Layout.
        let foreign_seal_pos = our_seal_pos + 1;

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        // File 0 claims (correctly, for ITSELF) that its own seal marker is
        // at `foreign_seal_pos`, one past where OUR Layout puts it.
        let thunk = layout::generate_file0(&layout::File0Params {
            label: &label,
            uuid: &uuid,
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: foreign_seal_pos as i32 + 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        });
        let mut thunk_padded = thunk.into_bytes();
        thunk_padded.resize(BS as usize, 0);
        if store.files.is_empty() {
            store.files.push(thunk_padded);
            store.syncs.push(false);
        } else {
            store.files[0] = thunk_padded;
        }

        // A real, parseable seal marker genuinely sits at `foreign_seal_pos`
        // — File 0 is telling the truth about ITSELF, just not about our plan.
        let seal_bytes = fixture_seal(&label, foreign_seal_pos, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        if store.files.len() <= foreign_seal_pos as usize {
            store
                .files
                .resize(foreign_seal_pos as usize + 1, Vec::new());
            store.syncs.resize(foreign_seal_pos as usize + 1, false);
        }
        store.files[foreign_seal_pos as usize] = seal_padded;

        let quarantined = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error")
        {
            ResumeOutcome::Quarantined(q) => q,
            ResumeOutcome::Confirming(_) => panic!(
                "expected Quarantined — the tape's own seal pointer disagrees with our \
                 Layout, so this must NOT be treated as exactly where we left off"
            ),
            ResumeOutcome::Ready(_) => panic!("expected Quarantined, got Ready"),
            ResumeOutcome::Interrupted(_) => panic!("expected Quarantined, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Quarantined, got Aborted: {}", a.reason),
        };
        match quarantined.reason {
            QuarantineReason::AlreadySealed { seal_position } => {
                assert_eq!(seal_position, foreign_seal_pos);
            }
            other => panic!("expected AlreadySealed, got {other:?}"),
        }
    }

    /// Condition 3 in isolation: this is the test that proves
    /// `resume_reconfirm_eligible` may never trust the position
    /// [`check_tape_contact`] already decided — it must re-derive it from
    /// File 0 itself. File 0's `[volume]` identity matches (condition 1
    /// holds) and its `[layout]` section is UNPARSEABLE (so the tape's own
    /// pointer cannot be read at all — condition 3 fails by construction),
    /// yet a real seal marker genuinely sits at exactly the position OUR
    /// Layout expects (condition 2 would look satisfied to anyone trusting
    /// `check_tape_contact`'s return value, since its caller-guess fallback
    /// finds it too — `check_tape_contact`'s own comment explains that
    /// fallback is safe for ITS contract, not for this one). A
    /// `resume_reconfirm_eligible` that trusted that returned position
    /// instead of re-reading File 0 would wrongly say eligible here.
    #[test]
    fn resume_quarantines_when_the_tapes_own_layout_section_is_unparseable() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let label = f.built.layout.label.clone();
        let uuid = f.built.layout.volume_uuid.clone();
        let seal_pos = f
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        // A genuine, correctly-shaped thunk (identity matches, and its
        // `[layout] seal_marker` value legitimately equals `seal_pos`) —
        // then mangle ONLY that one value into something that fails to
        // parse as the required integer, breaking `[layout]` alone. `[volume]`
        // is untouched, so the identity check still legitimately passes.
        let thunk = layout::generate_file0(&layout::File0Params {
            label: &label,
            uuid: &uuid,
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: seal_pos as i32 + 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        });
        let needle = format!("seal_marker = {seal_pos}\n");
        assert!(
            thunk.contains(&needle),
            "fixture assumption: the generator must emit `{needle:?}` verbatim"
        );
        let mangled = thunk.replacen(&needle, "seal_marker = \"oops\"\n", 1);
        let mut thunk_padded = mangled.into_bytes();
        thunk_padded.resize(BS as usize, 0);
        if store.files.is_empty() {
            store.files.push(thunk_padded);
            store.syncs.push(false);
        } else {
            store.files[0] = thunk_padded;
        }

        // Sanity: `[layout]` really is unparseable now, and `[volume]`
        // really does still parse — otherwise this test would not be
        // exercising what it claims to.
        let text_check = String::from_utf8_lossy(&store.files[0]);
        assert!(format::parse_id_thunk_layout_pointers(&text_check).is_err());
        assert!(format::parse_id_thunk_identity(&text_check).is_ok());

        // A real seal marker genuinely sits at OUR Layout's own seal
        // position — the caller-guess fallback inside `check_tape_contact`
        // will find it, since File 0's own pointer could not be read.
        let seal_bytes = fixture_seal(&label, seal_pos, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        if store.files.len() <= seal_pos as usize {
            store.files.resize(seal_pos as usize + 1, Vec::new());
            store.syncs.resize(seal_pos as usize + 1, false);
        }
        store.files[seal_pos as usize] = seal_padded;

        // Confirm the premise: `check_tape_contact` itself, called exactly
        // as `resume_checking` calls it, reports `AlreadySealed` at OUR
        // position via its caller-guess fallback — proving this scenario
        // really does reach the trap `resume_reconfirm_eligible` must not
        // fall into.
        match check_tape_contact(&mut store, &label, &uuid, Some(seal_pos)) {
            ContactOutcome::AlreadySealed { seal_position } => {
                assert_eq!(seal_position, seal_pos)
            }
            other => panic!(
                "test premise broken: expected check_tape_contact to report AlreadySealed \
                 via its caller-guess fallback, got {other:?}"
            ),
        }

        let quarantined = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error")
        {
            ResumeOutcome::Quarantined(q) => q,
            ResumeOutcome::Confirming(_) => panic!(
                "expected Quarantined — the tape's own [layout] pointer could not be read, \
                 so eligibility must never be inferred from check_tape_contact's caller-guess \
                 fallback"
            ),
            ResumeOutcome::Ready(_) => panic!("expected Quarantined, got Ready"),
            ResumeOutcome::Interrupted(_) => panic!("expected Quarantined, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Quarantined, got Aborted: {}", a.reason),
        };
        match quarantined.reason {
            QuarantineReason::AlreadySealed { seal_position } => {
                assert_eq!(seal_position, seal_pos);
            }
            other => panic!("expected AlreadySealed, got {other:?}"),
        }
    }

    /// #586, #587: a resume that meets another layout's File 0 (Layout 2
    /// whole, a Layout 1 body that is not TOML, a barcode with a quote)
    /// quarantines naming the layout and label, in the outcome and in the
    /// recorded event, and never says "corrupt".
    #[test]
    fn resume_quarantines_naming_another_layout() {
        use crate::volume::format::foreign_layouts as fl;
        for (n, file0) in [
            (2, fl::LAYOUT_2_FILE_0.to_string()),
            (2, fl::layout_2_file_0_bad_barcode()),
            (1, fl::LAYOUT_1_FILE_0.to_string()),
        ] {
            let f = make_fixture();
            let mut store = MemStore::new(BS as usize);
            let validated = f
                .built
                .into_validated(&f.keys, SliceCheck::Size, &mut store)
                .unwrap();
            let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
            let interrupted = match planned
                .execute_checking(&f.conn, &mut store, || true)
                .unwrap()
            {
                ExecuteOutcome::Interrupted(i) => i,
                _ => panic!("expected Interrupted"),
            };
            let mut padded = file0.into_bytes();
            padded.resize(BS as usize, 0);
            if store.files.is_empty() {
                store.files.push(padded);
                store.syncs.push(false);
            } else {
                store.files[0] = padded;
            }

            let quarantined = match interrupted
                .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
                .expect("resume must not hard-error")
            {
                ResumeOutcome::Quarantined(q) => q,
                _ => panic!("expected Quarantined"),
            };
            match &quarantined.reason {
                QuarantineReason::OtherLayout { other, .. } => {
                    assert_eq!(other.layout, n);
                    assert_eq!(other.label.as_deref(), Some("L6-0001"));
                }
                other => panic!("expected OtherLayout, got {other:?}"),
            }
            let event: String = f
                .conn
                .query_row(
                    "SELECT new_value FROM events WHERE action = 'write_quarantined'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(event.contains(&format!("volume of Layout {n}")), "{event}");
            assert!(event.contains("label \"L6-0001\""), "{event}");
            assert!(!event.contains("corrupt"), "{event}");
        }
    }

    #[test]
    fn resume_quarantines_on_id_thunk_identity_mismatch() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let interrupted = match planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap()
        {
            ExecuteOutcome::Interrupted(i) => i,
            _ => panic!("expected Interrupted"),
        };

        // Overwrite whatever landed at position 0 with a DIFFERENT volume's
        // id thunk — as if this tape actually belongs to a different,
        // unrelated session (e.g. the wrong cartridge got loaded).
        let wrong_params = layout::File0Params {
            label: "WRONGVOL",
            uuid: "00000000-0000-0000-0000-000000000000",
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files: 1,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        };
        let wrong_bytes = layout::generate_file0(&wrong_params).into_bytes();
        let mut padded = wrong_bytes;
        padded.resize(BS as usize, 0);
        if store.files.is_empty() {
            store.files.push(padded);
            store.syncs.push(false);
        } else {
            store.files[0] = padded;
        }

        let quarantined = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume_checking should not hard-error on a divergent tape")
        {
            ResumeOutcome::Quarantined(q) => q,
            other => panic!(
                "expected Quarantined on an id-thunk identity mismatch, got a different outcome \
                 ({} entries recorded)",
                match other {
                    ResumeOutcome::Ready(_) => "Ready",
                    ResumeOutcome::Interrupted(_) => "Interrupted",
                    ResumeOutcome::Aborted(_) => "Aborted",
                    ResumeOutcome::Confirming(_) => "Confirming",
                    ResumeOutcome::Quarantined(_) => unreachable!(),
                }
            ),
        };
        assert_eq!(quarantined.volume_id, f.volume_id);
        match quarantined.reason {
            QuarantineReason::IdentityMismatch {
                expected_label,
                found,
                ..
            } => {
                assert_eq!(expected_label, "SESSTEST");
                assert_eq!(found.unwrap().label, "WRONGVOL");
            }
            other => panic!("expected IdentityMismatch, got {other:?}"),
        }

        let (volume_status, volume_condition): (String, String) = f
            .conn
            .query_row(
                "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // ADR-0012's 2026-09-17 amendment (issue #242): the identity check's
        // finding is observed, not chosen -- it moves `observed_condition`
        // only, leaving `status` exactly as the fixture set it ('initialized').
        assert_eq!(
            volume_status, "initialized",
            "the resume writer must never touch status"
        );
        assert_eq!(volume_condition, "quarantined");

        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "aborted");

        // Issue #324: resume's divergence arms record their abort in the
        // same act as the status change — exactly one `write_quarantined`
        // row, so `adopt_aborted` has a recorded abort to be later than.
        assert_eq!(quarantine_event_count(&f.conn, f.volume_id), 1);
        assert!(recorded_abort_time(&f.conn, f.volume_id).unwrap().is_some());
    }

    // --- bonus: confirm's failure branch (never hit by behaviors 1-4) -----

    /// The four TDD-mandated behaviors never reach `confirm()`'s own fail
    /// branch: the happy-path test reaches `confirm()` only to pass, and the
    /// mismatch/ENOSPC/interrupt tests (plus
    /// `resume_quarantines_on_id_thunk_identity_mismatch`) all abort or
    /// quarantine before `confirm()` is ever called. None of them exercise
    /// what happens when a clean `execute`+`seal` is followed by tape bytes
    /// rotting (or a readback error) strictly between seal and confirm —
    /// caught only by the §5 chain walk itself, since that corruption
    /// happens after both L1 (validate) and L2 (execute's inline re-hash)
    /// have already passed. Added after the fact (like the two resume bonus
    /// tests above) because it covers already-implemented `confirm()` logic
    /// rather than driving new logic into existence — not a TDD red/green
    /// cycle.
    #[test]
    fn confirm_failure_quarantines_volume_and_aborts_writes_without_touching_staging() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");

        // Tape rots strictly AFTER seal(), so L1 (validate) and L2 (execute's
        // inline re-hash) never see it — only the §5 chain walk inside
        // confirm() can catch this. Flip a byte at offset 0 of a slice entry;
        // both fixture slices are >= 24 bytes, so offset 0 is always inside
        // the true (unpadded) region MemStore hashes.
        let slice_position = sealed_pending
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("fixture layout always has at least one slice entry");
        store.files[slice_position][0] ^= 0xFF;

        let outcome = sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not hard-error on a chain-walk mismatch");

        let quarantined = match outcome {
            ConfirmOutcome::Quarantined(q) => q,
            ConfirmOutcome::Sealed(_) => {
                panic!("expected Quarantined on a post-seal content mismatch, got Sealed")
            }
            // Negative control (ADR-0012's 2026-09-18 amendment, issues
            // #260/#267): a flipped content byte produces
            // `MismatchKind::ContentHashMismatch`, which
            // `proves_medium_bad()` rules TRUE — this path must stay
            // `Quarantined`, unchanged by the `Inconclusive` amendment. If
            // this ever fires, the amendment has been widened too far.
            ConfirmOutcome::Inconclusive(inc) => panic!(
                "a genuine content-hash mismatch must still quarantine (medium-proving), not \
                 go Inconclusive: {:?}",
                inc.evidence.mismatches
            ),
        };
        assert_eq!(quarantined.volume_id, f.volume_id);
        match quarantined.reason {
            QuarantineReason::ConfirmFailed(evidence) => {
                assert!(
                    !evidence.mismatches.is_empty(),
                    "expected at least one chain-walk mismatch"
                );
                assert_eq!(evidence.mismatches[0].position, slice_position as u32);
            }
            other => panic!("expected ConfirmFailed, got {other:?}"),
        }

        let (volume_status, volume_condition): (String, String) = f
            .conn
            .query_row(
                "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // ADR-0012's 2026-09-17 amendment (issue #242): the chain walk's
        // finding is observed, not chosen -- `status` is never touched by a
        // failed confirm (only the passing branch's transaction flips it to
        // 'sealed'), so it stays exactly what the fixture set ('initialized').
        assert_eq!(
            volume_status, "initialized",
            "the confirm writer must never touch status"
        );
        assert_eq!(volume_condition, "quarantined");

        // ALL writes rows abort, not just the one touching the corrupted
        // slice — confirm operates per-volume, not per-write.
        let write_statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!write_statuses.is_empty());
        assert!(write_statuses.iter().all(|s| s == "aborted"));

        // Confirm never touches staging either way (it only ever reads the
        // store, never the staging directory) — the corrupted slice's
        // ORIGINAL staged input file is untouched and still on disk.
        let staged_path = &f.units[0].slices[0].staging_path;
        assert!(
            staged_path.exists(),
            "confirm() must never delete/modify staging inputs"
        );

        // The audit feedback loop closes even on failure: a 'failed'
        // verification_sessions row is recorded, not just silently dropped.
        let vs_outcome: String = f
            .conn
            .query_row(
                "SELECT outcome FROM verification_sessions WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vs_outcome, "failed");
    }

    /// Negative control 1 (ADR-0012's 2026-09-18 amendment, issues
    /// #260/#267): a confirm whose ONLY mismatch is a short read
    /// (`MismatchKind::ContentUnreadable` — drive/transport evidence, not a
    /// medium-proving one) must go `Inconclusive`, not `Quarantined`: no
    /// seal, no `observed_condition` write, and `writes` left `interrupted`
    /// (never `aborted`) so `tapectl volume resume` can re-enter confirm.
    ///
    /// Contrast with `confirm_failure_quarantines_volume_and_aborts_writes_without_touching_staging`
    /// just above (negative control 2): THAT test flips a byte in place (same
    /// length), producing `ContentHashMismatch` (medium-proving) — unchanged,
    /// still `Quarantined`. THIS test truncates the on-tape bytes to fewer
    /// than the front index's declared size, producing a genuine short read.
    #[test]
    fn confirm_with_only_a_short_read_goes_inconclusive_not_quarantined() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");

        // Truncate one slice's ON-TAPE bytes to fewer than its declared
        // (true) size — a short read, never a hash disagreement (no hash is
        // ever computed: `chain_walk` checks `want_size > n_read` BEFORE
        // hashing). "first staged slice bytes" is 25 bytes; 5 is short.
        let slice_position = sealed_pending
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("fixture layout always has at least one slice entry");
        store.files[slice_position].truncate(5);

        let outcome = sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not hard-error on a short read");

        let inconclusive = match outcome {
            ConfirmOutcome::Inconclusive(inc) => inc,
            ConfirmOutcome::Sealed(_) => {
                panic!("expected Inconclusive on a short read, got Sealed")
            }
            ConfirmOutcome::Quarantined(q) => panic!(
                "a short read (drive/transport evidence only) must NOT quarantine — that is \
                 the exact false-quarantine this amendment exists to prevent. Got \
                 Quarantined: {:?}",
                match q.reason {
                    QuarantineReason::ConfirmFailed(e) => format!("{:?}", e.mismatches),
                    other => format!("{other:?}"),
                }
            ),
        };
        assert_eq!(inconclusive.volume_id, f.volume_id);
        assert_eq!(
            inconclusive.evidence.mismatches.len(),
            1,
            "exactly the one injected short read: {:?}",
            inconclusive.evidence.mismatches
        );
        assert_eq!(
            inconclusive.evidence.mismatches[0].kind,
            crate::store::MismatchKind::ContentUnreadable
        );
        assert!(!inconclusive.evidence.proves_medium_bad());

        // Does NOT seal: `volumes.status` is untouched (never 'sealed'), and
        // `observed_condition` is untouched too (never 'quarantined') —
        // nothing was learned about the medium.
        let (volume_status, volume_condition): (String, String) = f
            .conn
            .query_row(
                "SELECT status, observed_condition FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            volume_status, "initialized",
            "Inconclusive must never touch status"
        );
        assert_eq!(
            volume_condition, "ok",
            "Inconclusive must never write observed_condition — nothing was learned"
        );

        // `writes` rows move to 'interrupted', NOT 'aborted' — this is what
        // makes the session reachable again by `InterruptedSession::rehydrate`
        // (`WHERE status = 'interrupted'`), i.e. by `tapectl volume resume`.
        let write_statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!write_statuses.is_empty());
        assert!(
            write_statuses.iter().all(|s| s == "interrupted"),
            "expected every writes row 'interrupted', got {write_statuses:?}"
        );

        // The session is genuinely reachable by resume: rehydrate must find
        // it (this is the empirical proof, not just a status string).
        let rehydrated = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .expect("rehydrate should not error")
            .expect("an Inconclusive confirm must leave the session resumable");
        // Rehydration reads the frozen Layout back from `session_dir`, so
        // this alone proves resume has something real to work with.
        assert_eq!(rehydrated.layout().label, "SESSTEST");

        // The audit feedback loop closes even here: a 'failed'
        // verification_sessions row is recorded (same convention `volume
        // verify` uses for a non-medium-proving mismatch).
        let vs_outcome: String = f
            .conn
            .query_row(
                "SELECT outcome FROM verification_sessions WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vs_outcome, "failed");
    }

    /// The full lifecycle ADR-0012's 2026-09-21 amendment describes,
    /// end-to-end with no status-string shortcuts: execute -> seal ->
    /// confirm (Inconclusive, via a transient short read) -> the transient
    /// cause resolves -> rehydrate -> resume_checking (re-enters confirm
    /// instead of quarantining) -> confirm (Sealed). This is the empirical
    /// proof that "resume re-confirms" actually delivers a sealed copy, not
    /// just an outcome variant.
    #[test]
    fn inconclusive_confirm_is_resumed_to_a_genuine_seal() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");

        let slice_position = sealed_pending
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("fixture layout always has at least one slice entry");
        // The transient fault: truncate the on-tape bytes below the front
        // index's declared size. Saved so it can be "healed" below —
        // standing in for a drive that reads fine on the next attempt.
        let original_bytes = store.files[slice_position].clone();
        store.files[slice_position].truncate(5);

        match sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not hard-error on a short read")
        {
            ConfirmOutcome::Inconclusive(_) => {}
            ConfirmOutcome::Sealed(_) => panic!("expected Inconclusive first, got Sealed"),
            ConfirmOutcome::Quarantined(q) => {
                panic!(
                    "expected Inconclusive first, got Quarantined: {:?}",
                    q.reason
                )
            }
        }

        // The transient fault resolves — the tape reads fine now (a real
        // drive that had one bad pass, cleaned and retried).
        store.files[slice_position] = original_bytes;

        // Cross the same seam a real `tapectl volume resume` crosses:
        // rehydrate from durable state alone, never the in-memory session.
        let rehydrated = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("an Inconclusive confirm must leave the session resumable");

        let sealed_pending_again = match rehydrated
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error")
        {
            ResumeOutcome::Confirming(pending) => pending,
            ResumeOutcome::Quarantined(q) => panic!(
                "expected Confirming — this is exactly the tape this session sealed, got \
                 Quarantined: {:?}",
                q.reason
            ),
            ResumeOutcome::Ready(_) => panic!("expected Confirming, got Ready"),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        };

        match sealed_pending_again
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not error on the healed tape")
        {
            ConfirmOutcome::Sealed(s) => assert_eq!(s.label, "SESSTEST"),
            ConfirmOutcome::Quarantined(q) => {
                panic!(
                    "expected Sealed on the healed tape, got Quarantined: {:?}",
                    q.reason
                )
            }
            ConfirmOutcome::Inconclusive(inc) => panic!(
                "expected Sealed on the healed tape, got Inconclusive again: {:?}",
                inc.evidence.mismatches
            ),
        }

        let (volume_status, write_status): (String, String) = f
            .conn
            .query_row(
                "SELECT v.status, w.status FROM volumes v JOIN writes w ON w.volume_id = v.id \
                 WHERE v.id = ?1",
                params![f.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(volume_status, "sealed");
        assert_eq!(write_status, "completed");
    }

    // --- issue #277: the seal is RECORDED, not inferred -------------------
    //
    // ADR-0012's 2026-09-21 correction to its own preceding amendment. The
    // preceding amendment's `resume_reconfirm_eligible` machinery (tested
    // above) routes every one of its three conditions through
    // `ContactFacts::probe_seal`, which cannot distinguish "no marker here"
    // from "a read error at this position" — deliberately, for the
    // fresh-write path. On resume that conflation is fatal: an `Inconclusive`
    // confirm's own `MismatchKind::SealUnreadable` is exactly a read error at
    // the seal position, so the very seal a session wrote is the one seal
    // resume cannot see. These tests exercise the fixture detail none of
    // commit 8b061b7's five resume tests cover: a seal position that
    // outright ERRORS on read, not one that parses to something else or
    // merely disagrees.

    /// A `Store` wrapping a `MemStore` that panics if `execute` or
    /// `reposition_for_resume` is called. Once `volumes.sealed_at` is
    /// recorded, `resume_checking` must never attempt either — doing so
    /// would be a write-path operation (a second seal marker, or a
    /// reposition ahead of one) against a cartridge ADR-0003 says is already
    /// immutable. `capacity` and `read_file` delegate normally: revalidation
    /// and the contact/seal probes both need to read.
    struct NoWriteStore(MemStore);

    impl Store for NoWriteStore {
        crate::delegate_store!(0: capacity, read_file, eod_at_or_before, early_warning, files_on_medium);
        fn execute(&mut self, _src: &mut dyn std::io::Read, _len: u64, _sync: bool) -> Result<u64> {
            panic!(
                "issue #277: resume must never write once `volumes.sealed_at` is recorded — \
                 this would write a second seal marker to a physically sealed cartridge"
            );
        }
        fn reposition_for_resume(&mut self, _file_index: u32) -> Result<()> {
            panic!(
                "issue #277: resume must never reposition once `volumes.sealed_at` is \
                 recorded — that is a write-path operation against an already-sealed tape"
            );
        }
    }

    /// THE headline regression for issue #277. Builds exactly the scenario
    /// ADR-0012's 2026-09-21 correction names: execute finishes, `seal()`
    /// succeeds (a real seal marker goes on tape, and — simulating what
    /// `write::finish_session` does at its one call site — `sealed_at` is
    /// recorded), then the seal position becomes UNREADABLE (an outright
    /// read error, not a parseable-but-different marker and not a short
    /// read — both of those are already covered elsewhere). Before Change 3,
    /// `check_tape_contact` cannot tell "sealed but this read failed" apart
    /// from "never sealed" (`ContactFacts::probe_seal` returns `false` for a
    /// read error exactly as it does for "no marker here"), reports
    /// `Matches`, and resume falls through the (until now empty)
    /// `Blank | Matches` arm straight toward `reposition_for_resume` and a
    /// second `seal()` — a write against a physically sealed cartridge,
    /// ADR-0003 bypassed. `NoWriteStore` turns that fallthrough into an
    /// immediate panic instead of a silent pass, so red is unambiguous.
    #[test]
    fn resume_never_rewrites_a_sealed_tape_when_the_seal_position_is_unreadable() {
        let f = make_fixture();
        let mut inner = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut inner)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut inner, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };

        let seal_pos = ready
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;

        let sealed_pending = ready.seal(&mut inner).expect("seal should succeed");

        // Change 2's effect, simulated exactly where it happens in
        // production (`write::finish_session`, immediately after
        // `ready.seal` returns `Ok` — `ReadyToSeal::seal` itself takes no
        // `Connection`).
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();

        // Simulate the crash: a real `Inconclusive` confirm (or a crash
        // mid-confirm swept by `recover_orphaned_sessions`) leaves `writes`
        // 'interrupted' — the only status `InterruptedSession::rehydrate`
        // will adopt.
        mark_writes(&f.conn, &sealed_pending.write_ids, "interrupted").unwrap();

        // The fixture's load-bearing premise, checked rather than assumed:
        // the seal marker really is the last file on the (simulated) tape,
        // so popping it below removes exactly the seal and nothing else.
        assert_eq!(
            inner.files.len() as u32 - 1,
            seal_pos,
            "fixture premise: the seal marker must be the last entry"
        );
        // The defect's trigger: the seal position becomes unreadable.
        inner.files.pop();

        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("an Inconclusive-confirm-shaped interruption must be resumable");

        let mut store = NoWriteStore(inner);
        let outcome = interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error, and must not panic via NoWriteStore either");

        match outcome {
            ResumeOutcome::Confirming(_) => {}
            ResumeOutcome::Ready(_) => panic!(
                "issue #277: an unreadable seal position must not be inferred as \"never \
                 sealed\" when `sealed_at` says otherwise — expected Confirming, got Ready \
                 (the shape that leads straight to a second seal() call in finish_session)"
            ),
            ResumeOutcome::Quarantined(q) => panic!(
                "expected Confirming (sealed_at recorded), got Quarantined: {:?}",
                q.reason
            ),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        }

        // No side effect at all: this arm returns before touching `writes`
        // again — only a completed confirm() moves it from here.
        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            write_status, "interrupted",
            "the Confirming arm must not touch `writes` — only a completed confirm() does"
        );
    }

    /// The `Blank`-half twin of the test above (issue #277): File 0 is ALSO
    /// unreadable, so `check_tape_contact` reports `Blank` instead of
    /// `Matches` — the ADR names this shape explicitly ("`Blank` reaches the
    /// same line when File 0 is transiently unreadable"). A recorded
    /// `sealed_at` must win here exactly as it does for `Matches`: resume
    /// must re-enter confirm, never reposition or seal.
    #[test]
    fn resume_never_rewrites_a_sealed_tape_when_file_zero_is_also_unreadable() {
        let f = make_fixture();
        let mut inner = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut inner)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut inner, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut inner).expect("seal should succeed");

        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        mark_writes(&f.conn, &sealed_pending.write_ids, "interrupted").unwrap();

        // Both File 0 (position 0) and the seal marker (the last file) are
        // now unreadable — `check_tape_contact` falls through its
        // `file_zero_present` branch entirely and reports `Blank`.
        inner.files.clear();

        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("an Inconclusive-confirm-shaped interruption must be resumable");

        let mut store = NoWriteStore(inner);
        match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error, and must not panic via NoWriteStore either")
        {
            ResumeOutcome::Confirming(_) => {}
            ResumeOutcome::Ready(_) => panic!(
                "issue #277: a Blank contact reading must not override a recorded seal — \
                 expected Confirming, got Ready"
            ),
            ResumeOutcome::Quarantined(q) => panic!(
                "expected Confirming (sealed_at recorded), got Quarantined: {:?}",
                q.reason
            ),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        }
    }

    /// The necessary contrast to the two tests above (issue #277): when
    /// `sealed_at` is genuinely NULL — `seal()` never ran, only `execute`
    /// finished before the crash — resume must still reach `Ready`, so the
    /// caller (`write::finish_session`) goes on to call `seal()` for the
    /// first time. A fix that made resume unconditionally re-confirm instead
    /// of sealing would silently strand every session interrupted between
    /// execute finishing and seal ever running — this is the case a naive
    /// fix breaks.
    #[test]
    fn resume_still_seals_when_the_seal_was_never_recorded() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut store, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };

        // The checked premise: execute really did finish (every slice is
        // recorded 'written'), so this is genuinely case (a) — "execute
        // finished, seal() never ran" — not an early interruption.
        let total_slices = ready
            .built
            .layout
            .entries
            .iter()
            .filter(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .count();
        assert_eq!(
            count_written_slices(&f.conn, &ready.write_ids).unwrap(),
            total_slices,
            "fixture premise: execute must have written every slice"
        );

        // `seal()` is deliberately never called. Simulate the crash: a real
        // crash here leaves `writes` 'in_progress', and
        // `recover_orphaned_sessions` sweeps it to 'interrupted' before any
        // command holds a `Connection`.
        mark_writes(&f.conn, &ready.write_ids, "interrupted").unwrap();

        let sealed_at: Option<String> = f
            .conn
            .query_row(
                "SELECT sealed_at FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sealed_at.is_none(),
            "seal() never ran in this test; sealed_at must be NULL"
        );

        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("resumable");

        let ready_again = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not hard-error")
        {
            ResumeOutcome::Ready(r) => r,
            ResumeOutcome::Confirming(_) => panic!(
                "issue #277: sealed_at is NULL — the seal is still owed. Expected Ready, got \
                 Confirming"
            ),
            ResumeOutcome::Quarantined(q) => {
                panic!("expected Ready, got Quarantined: {:?}", q.reason)
            }
            ResumeOutcome::Interrupted(_) => panic!("expected Ready, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Ready, got Aborted: {}", a.reason),
        };

        let sealed_pending = ready_again.seal(&mut store).expect("seal should succeed");
        match sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not error")
        {
            ConfirmOutcome::Sealed(s) => assert_eq!(s.label, "SESSTEST"),
            ConfirmOutcome::Quarantined(q) => {
                panic!("expected Sealed, got Quarantined: {:?}", q.reason)
            }
            ConfirmOutcome::Inconclusive(inc) => panic!(
                "expected Sealed, got Inconclusive: {:?}",
                inc.evidence.mismatches
            ),
        }

        let volume_status: String = f
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(volume_status, "sealed");
    }

    // ── issue #460: an unreadable seal is not "no seal" ──

    /// A `Store` over a `MemStore` whose read at ONE position fails as a
    /// drive fails a read it cannot complete -- not as a tape fails one
    /// past its end. `execute` and `reposition_for_resume` panic, as in
    /// [`NoWriteStore`]: a resume that reaches either has decided to write
    /// to a tape whose seal it could not read.
    struct SealReadFails {
        inner: MemStore,
        position: u32,
    }

    impl Store for SealReadFails {
        crate::delegate_store!(inner: capacity, early_warning, files_on_medium);
        fn execute(&mut self, _src: &mut dyn std::io::Read, _len: u64, _sync: bool) -> Result<u64> {
            panic!("issue #460: a resume that cannot read the seal must not write");
        }
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            if position == self.position {
                return Err(TapectlError::TapeIo(
                    "read: Input/output error (os error 5)".to_string(),
                ));
            }
            self.inner.read_file(position, sink)
        }
        fn reposition_for_resume(&mut self, _file_index: u32) -> Result<()> {
            panic!("issue #460: a resume that cannot read the seal must not reposition");
        }
    }

    /// What [`interrupted_after_seal`] leaves: the session, its tape and the
    /// directories the session's files live in (which must outlive it).
    struct AfterSeal {
        conn: Connection,
        keys: KeyAvailability,
        interrupted: InterruptedSession,
        volume_id: i64,
        store: MemStore,
        seal_pos: u32,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    /// An interrupted session whose tape holds a real seal marker (the
    /// session's own `seal()` ran) and whose `sealed_at` is recorded only
    /// when `record_sealed_at`: `false` is the window between `seal()`
    /// returning and `finish_session` writing it (issue #460).
    fn interrupted_after_seal(f: Fixture, record_sealed_at: bool) -> AfterSeal {
        let mut inner = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut inner)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut inner, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let seal_pos = ready
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as u32;
        let sealed_pending = ready.seal(&mut inner).expect("seal should succeed");
        if record_sealed_at {
            f.conn
                .execute(
                    "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                    params![f.volume_id],
                )
                .unwrap();
        }
        mark_writes(&f.conn, &sealed_pending.write_ids, "interrupted").unwrap();
        assert_eq!(
            inner.files.len() as u32 - 1,
            seal_pos,
            "fixture premise: the seal marker is the last file, and it is on the tape"
        );
        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("resumable");
        AfterSeal {
            conn: f.conn,
            keys: f.keys,
            interrupted,
            volume_id: f.volume_id,
            store: inner,
            seal_pos,
            _dirs: (f._slices_dir, f._session_dir),
        }
    }

    fn volume_sealed_at(conn: &Connection, volume_id: i64) -> Option<String> {
        conn.query_row(
            "SELECT sealed_at FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Issue #460, the hole ADR-0012's 2026-09-21 amendment left: the
    /// process died after `seal()` returned and before `sealed_at` was
    /// written, so the catalog says the seal is owed; the tape holds it, and
    /// the drive cannot read it now. "The read failed" is not "there is no
    /// seal" -- the tape does not end before that position -- so resume
    /// refuses, writes nothing and leaves the session as it was. Before the
    /// fix this was `Matches`, then `reposition_for_resume` and a second
    /// `seal()` over a sealed tape (`SealReadFails` panics there).
    #[test]
    fn resume_refuses_when_the_seal_does_not_read_and_is_not_recorded() {
        let AfterSeal {
            conn,
            keys,
            interrupted,
            volume_id,
            store: inner,
            seal_pos,
            _dirs,
        } = interrupted_after_seal(make_fixture(), false);
        let mut store = SealReadFails {
            inner,
            position: seal_pos,
        };

        let err =
            match interrupted.resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            {
                Err(e) => e,
                Ok(_) => panic!("a seal that cannot be read must stop the resume"),
            };
        let msg = err.to_string();
        assert!(msg.contains("seal marker could not be read"), "{msg}");
        assert!(msg.contains("tapectl volume verify"), "{msg}");

        let write_status: String = conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(write_status, "interrupted", "the session stays resumable");
        assert!(
            volume_sealed_at(&conn, volume_id).is_none(),
            "nothing was learned about the seal"
        );
    }

    /// The control that keeps today's behaviour for a RECORDED seal: the
    /// same unreadable seal, `sealed_at` set. The seal is owed to no one;
    /// resume re-enters confirm (which reads the seal first and finds it
    /// unreadable itself), writing and repositioning nothing.
    #[test]
    fn resume_re_enters_confirm_when_the_seal_does_not_read_and_is_recorded() {
        let AfterSeal {
            conn,
            keys,
            interrupted,
            store: inner,
            seal_pos,
            _dirs,
            ..
        } = interrupted_after_seal(make_fixture(), true);
        let mut store = SealReadFails {
            inner,
            position: seal_pos,
        };
        match interrupted
            .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            .expect("a recorded seal re-enters confirm")
        {
            ResumeOutcome::Confirming(_) => {}
            ResumeOutcome::Ready(_) => panic!("expected Confirming, got Ready"),
            ResumeOutcome::Quarantined(q) => {
                panic!("expected Confirming, got Quarantined: {:?}", q.reason)
            }
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        }
    }

    /// Issue #460, the second half: a resume that re-confirms a tape it
    /// finds sealed must RECORD the seal, as `finish_session` does at the
    /// one place `seal()` returns. Otherwise a first resume re-confirms and
    /// leaves `sealed_at` NULL, and a second resume that cannot read the
    /// seal is told it is still owed. The time recorded is the seal
    /// marker's own, in the catalog's form.
    #[test]
    fn a_resume_that_re_confirms_a_sealed_tape_records_when_it_was_sealed() {
        let AfterSeal {
            conn,
            keys,
            interrupted,
            volume_id,
            mut store,
            seal_pos,
            _dirs,
        } = interrupted_after_seal(make_fixture(), false);
        let on_tape = {
            let bytes = &store.files[seal_pos as usize];
            format::parse_seal_marker(&String::from_utf8_lossy(bytes))
                .expect("the seal on the tape parses")
                .sealed_at
        };
        let expected = format::catalog_timestamp(&on_tape).expect("RFC 3339");
        assert!(volume_sealed_at(&conn, volume_id).is_none());

        match interrupted
            .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            .expect("a sealed tape of this session re-enters confirm")
        {
            ResumeOutcome::Confirming(_) => {}
            ResumeOutcome::Ready(_) => panic!("expected Confirming, got Ready"),
            ResumeOutcome::Quarantined(q) => {
                panic!("expected Confirming, got Quarantined: {:?}", q.reason)
            }
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        }

        assert_eq!(
            volume_sealed_at(&conn, volume_id).as_deref(),
            Some(expected.as_str())
        );
    }

    /// The write-once half: a `sealed_at` already recorded is never moved
    /// (the same `COALESCE` `finish_session` uses).
    #[test]
    fn a_resume_that_re_confirms_never_moves_a_recorded_sealed_at() {
        let AfterSeal {
            conn,
            keys,
            interrupted,
            volume_id,
            mut store,
            _dirs,
            ..
        } = interrupted_after_seal(make_fixture(), false);
        conn.execute(
            "UPDATE volumes SET sealed_at = '2020-01-02 03:04:05' WHERE id = ?1",
            params![volume_id],
        )
        .unwrap();
        match interrupted
            .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            .expect("re-enters confirm")
        {
            ResumeOutcome::Confirming(_) => {}
            _ => panic!("expected Confirming"),
        }
        assert_eq!(
            volume_sealed_at(&conn, volume_id).as_deref(),
            Some("2020-01-02 03:04:05")
        );
    }

    /// A foreign sealed tape must not stamp OUR row: the quarantine path
    /// (identity or position disagreement) records no `sealed_at`.
    #[test]
    fn a_quarantined_resume_does_not_record_a_sealed_at() {
        let AfterSeal {
            conn,
            keys,
            interrupted,
            volume_id,
            mut store,
            _dirs,
            ..
        } = interrupted_after_seal(make_fixture(), false);
        // The same sealed tape, but File 0 now names another volume.
        let renamed = String::from_utf8_lossy(&store.files[0])
            .replace("SESSTEST", "OTHERVOL")
            .into_bytes();
        assert_eq!(renamed.len(), store.files[0].len());
        store.files[0] = renamed;
        match interrupted
            .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            .expect("quarantines")
        {
            ResumeOutcome::Quarantined(_) => {}
            _ => panic!("expected Quarantined"),
        }
        assert!(volume_sealed_at(&conn, volume_id).is_none());
    }

    /// The tape a session left, on the in-memory tape that has the st
    /// driver's open semantics, write-protected and opened `mode` — what
    /// `volume resume` gets from `TapeStore::open_as` on a sealed tape
    /// shelved with its tab set (issue #407).
    fn protected_drive(
        files: &[Vec<u8>],
        mode: crate::store::OpenMode,
    ) -> (
        crate::store::TapeStore,
        crate::tape::fake::FakeTape,
        crate::store::injected::InjectedDrive,
    ) {
        let fake = crate::tape::fake::FakeTape::with_files(files.to_vec(), BS as usize);
        fake.write_protect();
        let drive = crate::store::injected::InjectedDrive::install(&fake);
        let store = crate::store::TapeStore::open_as(
            "/nonexistent/tapectl-resume-nst",
            BS as usize,
            mode,
            0,
        )
        .expect("a read-only open of a protected tape succeeds");
        (store, fake, drive)
    }

    /// Issue #407: a session whose seal is RECORDED is `confirm_only`, and
    /// `volume resume` opens the drive read-only on that answer. Its resume
    /// really does run on a read-only drive: over a write-protected tape
    /// opened read-only, it re-enters confirm and the confirm passes —
    /// nothing tried to write (the fake refuses a write through a read-only
    /// open with EBADF, as st does).
    #[test]
    fn a_resume_whose_seal_is_recorded_is_confirm_only_and_runs_read_only() {
        use crate::store::OpenMode;

        let f = make_fixture();
        let mut inner = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut inner)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut inner, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut inner).expect("seal should succeed");
        // `write::finish_session`'s record of the seal, then the crash.
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        mark_writes(&f.conn, &sealed_pending.write_ids, "interrupted").unwrap();

        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("resumable");
        assert!(interrupted.confirm_only(&f.conn).unwrap());

        let (mut store, fake, _drive) = protected_drive(&inner.files, OpenMode::ReadOnly);
        let pending = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("a confirm-only resume runs on a read-only drive")
        {
            ResumeOutcome::Confirming(p) => p,
            ResumeOutcome::Ready(_) => panic!("expected Confirming, got Ready"),
            ResumeOutcome::Quarantined(q) => panic!("expected Confirming: {:?}", q.reason),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        };
        match pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not error")
        {
            ConfirmOutcome::Sealed(s) => assert_eq!(s.label, "SESSTEST"),
            ConfirmOutcome::Quarantined(q) => panic!("expected Sealed: {:?}", q.reason),
            ConfirmOutcome::Inconclusive(inc) => {
                panic!("expected Sealed: {:?}", inc.evidence.mismatches)
            }
        }
        assert_eq!(fake.opens(), vec![OpenMode::ReadOnly]);
    }

    /// The control for the test above: a session that still OWES its seal
    /// is not `confirm_only` — its resume goes on to `seal()`, which writes —
    /// and on a read-only drive that write is refused. So the open mode
    /// `volume resume` picks from `confirm_only` is load-bearing, and the
    /// fake's read-only refusal is real.
    #[test]
    fn a_resume_that_still_owes_its_seal_is_not_confirm_only() {
        use crate::store::OpenMode;

        let f = make_fixture();
        let mut inner = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut inner)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut inner, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        mark_writes(&f.conn, &ready.write_ids, "interrupted").unwrap();

        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("resumable");
        assert!(!interrupted.confirm_only(&f.conn).unwrap());

        let (mut store, _fake, _drive) = protected_drive(&inner.files, OpenMode::ReadOnly);
        let ready_again = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume reaches the seal it owes")
        {
            ResumeOutcome::Ready(r) => r,
            _ => panic!("expected Ready: the seal is still owed"),
        };
        let err = ready_again
            .seal(&mut store)
            .err()
            .expect("a seal through a read-only open must fail")
            .to_string();
        assert!(err.contains("Bad file descriptor"), "{err}");
    }

    /// `sealed_at` is write-once and must NEVER be cleared by any confirm
    /// outcome (issue #277) — in particular not by an `Inconclusive`
    /// confirm's own `mark_writes(..., "interrupted")`, which is precisely
    /// the transition that, without this column, erases the distinction
    /// between "never sealed" and "sealed, but this readback failed".
    #[test]
    fn sealed_at_survives_an_inconclusive_confirms_mark_writes() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");

        // Change 2's effect, simulated at the point `write::finish_session`
        // records it.
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let sealed_at_before: String = f
            .conn
            .query_row(
                "SELECT sealed_at FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();

        // A short read -> Inconclusive, same fixture as
        // `confirm_with_only_a_short_read_goes_inconclusive_not_quarantined`.
        let slice_position = sealed_pending
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("fixture layout always has at least one slice entry");
        store.files[slice_position].truncate(5);

        match sealed_pending
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .expect("confirm should not hard-error on a short read")
        {
            ConfirmOutcome::Inconclusive(_) => {}
            ConfirmOutcome::Sealed(_) => panic!("expected Inconclusive, got Sealed"),
            ConfirmOutcome::Quarantined(q) => {
                panic!("expected Inconclusive, got Quarantined: {:?}", q.reason)
            }
        }

        let write_status: String = f
            .conn
            .query_row(
                "SELECT status FROM writes WHERE volume_id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            write_status, "interrupted",
            "confirm's Inconclusive branch moves writes to 'interrupted' via mark_writes"
        );

        let sealed_at_after: String = f
            .conn
            .query_row(
                "SELECT sealed_at FROM volumes WHERE id = ?1",
                params![f.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sealed_at_before, sealed_at_after,
            "mark_writes(..., 'interrupted') must never clear sealed_at — that survival is \
             the entire point of recording it"
        );
    }

    // --- check_tape_contact: the shared File-0 + seal-marker check (#27) ---
    //
    // Pure: no `Connection`, no DB access — MemStore only. These pin the
    // exact algorithm `resume_checking` (above) and the fresh-write path
    // (`write::check_fresh_write_contact`) both run, so the two callers
    // cannot silently diverge. `resume_quarantines_on_id_thunk_identity_mismatch`
    // and `resume_refuses_a_tape_that_already_carries_a_seal_marker` above
    // already exercise this same code through `resume_checking`; these tests
    // exercise it directly, including shapes (`seal_position = None`) that
    // only the fresh-write caller ever produces.

    const CONTACT_LABEL: &str = "SESSTEST";
    const CONTACT_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";

    fn contact_id_thunk_bytes(label: &str, uuid: &str, total_files: i32) -> Vec<u8> {
        let thunk = layout::generate_file0(&layout::File0Params {
            label,
            uuid,
            media_type: "LTO-6",
            tapectl_version: "0.1.0-test",
            nominal_capacity: 1,
            mam_capacity: 1,
            total_files,
            mam_manufacturer: "",
            mam_serial: "",
            mam_length: 0,
            mam_loads: 0,
            created_at: "2026-07-28T00:00:00Z",
            cartridge_identity_source: None,
        });
        let mut padded = thunk.into_bytes();
        padded.resize(BS as usize, 0);
        padded
    }

    /// Writes `bytes` into `store.files[position]`, growing the (contiguous)
    /// vec with empty placeholder files if needed — mirrors how the session
    /// bonus tests above stage a MemStore by hand.
    fn put_file(store: &mut MemStore, position: usize, bytes: Vec<u8>) {
        if store.files.len() <= position {
            store.files.resize(position + 1, Vec::new());
            store.syncs.resize(position + 1, false);
        }
        store.files[position] = bytes;
    }

    #[test]
    fn check_tape_contact_blank_tape_with_a_known_seal_position_proceeds() {
        // volume_write's shape on a genuinely blank cartridge: a real Layout
        // (so `seal_position` is `Some`), but nothing at all on tape yet.
        let mut store = MemStore::new(BS as usize);
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(5));
        assert_eq!(outcome, ContactOutcome::Blank);
    }

    #[test]
    fn check_tape_contact_blank_tape_with_no_seal_position_proceeds() {
        // volume_init's shape: no Layout yet at all, so nothing to check
        // beyond File 0 (see `check_tape_contact`'s doc comment on why this
        // costs nothing in practice).
        let mut store = MemStore::new(BS as usize);
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        assert_eq!(outcome, ContactOutcome::Blank);
    }

    #[test]
    fn check_tape_contact_matches_when_identity_agrees_and_seal_position_is_unwritten() {
        // THE critical fresh-write happy path (not just "blank tape"):
        // `volume_init` already stamped this exact tape's File 0 with this
        // exact label+uuid; `volume_write` runs next, on the SAME physical
        // tape, with a real Layout (`seal_position = Some`) but nothing
        // written at that position yet. This must proceed — refusing here
        // would break ordinary, correct usage, not just the wrong-tape case.
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 8),
        );
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(7));
        assert_eq!(outcome, ContactOutcome::Matches);
    }

    /// `volume-format-v3.md` §7.6 (item 269; #560): File 0 of another
    /// layout's volume, with its seal at file 5, is known by its
    /// label and layout and nothing else. The seal is not located, read or
    /// parsed: no caller can take "sealed" or "unsealed" from it.
    #[test]
    fn check_tape_contact_a_tapectl_volume_of_another_layout_is_named_and_its_seal_unread() {
        use crate::volume::format::foreign_layouts as f;
        for (layout, file0, seal) in [
            (
                2,
                f::LAYOUT_2_FILE_0.to_string(),
                f::LAYOUT_2_SEAL.to_string(),
            ),
            (4, f::layout_4_file_0(), f::layout_4_seal()),
        ] {
            for seal_position in [None, Some(5), Some(9)] {
                let mut store = MemStore::new(BS as usize);
                let mut f0 = file0.clone().into_bytes();
                f0.resize(BS as usize, 0);
                put_file(&mut store, 0, f0);
                let mut sl = seal.clone().into_bytes();
                sl.resize(BS as usize, 0);
                put_file(&mut store, 5, sl);
                let (outcome, facts) =
                    contact_report(&mut store, CONTACT_LABEL, CONTACT_UUID, seal_position);
                assert_eq!(
                    outcome,
                    ContactOutcome::OtherLayout(format::OtherLayout {
                        layout,
                        label: Some(f::LABEL.to_string()),
                    }),
                    "layout {layout}, {seal_position:?}"
                );
                assert!(
                    facts.seal_bytes(5).is_none(),
                    "layout {layout}: the seal was read"
                );
            }
        }
    }

    /// The same label and uuid as the caller's own, on another layout: still
    /// another layout, never `Matches` (a resume would write over it).
    #[test]
    fn check_tape_contact_another_layout_with_the_callers_own_identity_is_not_a_match() {
        use crate::volume::format::foreign_layouts as f;
        let mut store = MemStore::new(BS as usize);
        let mut f0 = f::LAYOUT_2_FILE_0.as_bytes().to_vec();
        f0.resize(BS as usize, 0);
        put_file(&mut store, 0, f0);
        let outcome = check_tape_contact(&mut store, f::LABEL, f::UUID, Some(5));
        assert!(
            matches!(outcome, ContactOutcome::OtherLayout(_)),
            "{outcome:?}"
        );
    }

    /// A File 0 that is not tapectl's stays "not written by tapectl", even
    /// when it happens to say `layout_version` (positive control for the
    /// classification: it needs a tapectl identity, not a number).
    #[test]
    fn check_tape_contact_a_foreign_file_zero_stating_a_layout_is_still_foreign() {
        let mut store = MemStore::new(BS as usize);
        let mut f0 = b"[volume]\nlayout_version = 9\nsomething = 1\n".to_vec();
        f0.resize(BS as usize, 0);
        put_file(&mut store, 0, f0);
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        assert_eq!(outcome, ContactOutcome::IdentityMismatch { found: None });
    }

    #[test]
    fn check_tape_contact_matches_when_identity_agrees_and_no_seal_position_given() {
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 8),
        );
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        assert_eq!(outcome, ContactOutcome::Matches);
    }

    #[test]
    fn check_tape_contact_identity_mismatch_reports_found_identity() {
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes("WRONGVOL", "00000000-0000-0000-0000-000000000000", 8),
        );
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        match outcome {
            ContactOutcome::IdentityMismatch { found } => {
                let found = found.expect("File 0 parsed, just disagreed");
                assert_eq!(found.label, "WRONGVOL");
                assert_eq!(found.uuid, "00000000-0000-0000-0000-000000000000");
            }
            other => panic!("expected IdentityMismatch, got {other:?}"),
        }
    }

    /// Issue #327: File 0 present with ZERO bytes — a filemark at BOT.
    /// `TapeStore::read_file` returns `Ok(0)` for it (the first read hits
    /// the filemark), which `MemStore` models as an empty recorded file. It
    /// is its own finding, neither `Blank` (a blank tape's File 0 read
    /// FAILS) nor an unparseable `IdentityMismatch`.
    #[test]
    fn check_tape_contact_empty_file_zero_is_its_own_finding() {
        for seal_position in [None, Some(5)] {
            let mut store = MemStore::new(BS as usize);
            put_file(&mut store, 0, Vec::new());
            let outcome =
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, seal_position);
            assert_eq!(outcome, ContactOutcome::EmptyFileZero, "{seal_position:?}");
        }
    }

    /// Issue #327's positive control: a File 0 of zero-FILLED bytes is not
    /// empty — it has bytes, and they do not parse. It stays the
    /// unparseable `IdentityMismatch`, so the empty check keys on length,
    /// not on content.
    #[test]
    fn check_tape_contact_zero_filled_file_zero_is_unparseable_not_empty() {
        let mut store = MemStore::new(BS as usize);
        put_file(&mut store, 0, vec![0u8; BS as usize]);
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        assert_eq!(outcome, ContactOutcome::IdentityMismatch { found: None });
    }

    #[test]
    fn check_tape_contact_identity_mismatch_when_file_zero_is_unparseable_garbage() {
        // Readable but not valid TOML at all: ambiguous, so treated as a
        // mismatch (never overwrite on ambiguity) — `found` is `None`, not a
        // crash.
        let mut store = MemStore::new(BS as usize);
        put_file(&mut store, 0, b"not a tapectl id thunk at all".to_vec());
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None);
        match outcome {
            ContactOutcome::IdentityMismatch { found } => assert!(found.is_none()),
            other => panic!("expected IdentityMismatch{{found: None}}, got {other:?}"),
        }
    }

    #[test]
    fn check_tape_contact_already_sealed_when_seal_position_parses() {
        // Identity matches (it genuinely is "this" volume) but the tape is
        // already sealed — mirrors `resume_refuses_a_tape_that_already_carries_a_seal_marker`,
        // proving the same outcome is reachable directly, not only through
        // `resume_checking`.
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 6),
        );
        let seal_bytes = fixture_seal(CONTACT_LABEL, 5, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        put_file(&mut store, 5, seal_padded);

        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(5));
        match outcome {
            ContactOutcome::AlreadySealed { seal_position } => assert_eq!(seal_position, 5),
            other => panic!("expected AlreadySealed, got {other:?}"),
        }
    }

    #[test]
    /// Issue #208, the pre-production review's highest-severity finding.
    ///
    /// The sibling test below covers a foreign SEALED tape. This one is the
    /// case that was NOT covered and was the actual hole: identity MATCHES
    /// -- the tape really does hold this volume -- and the tape is sealed,
    /// but the caller's `seal_position` points somewhere else.
    ///
    /// That is `volume_write`'s ordinary shape. Its layout is built from
    /// whatever is staged now, so its seal-marker entry lands where the NEW
    /// content would end, not where the existing seal sits. Reachable
    /// whenever the catalog still believes the volume is writable while the
    /// tape is already sealed -- a DB restored from a backup predating the
    /// write, or a row `catalog rebuild` deliberately left alone (#158).
    /// Before the fix this returned `Matches` and a sealed tape was
    /// overwritten, with no `--force` required and nothing to refuse it:
    /// ADR-0003 says sealed volumes are immutable and no flag reaches that.
    ///
    /// Deliberately passes caller `seal_position` 7 against a real seal at
    /// 5, so the test fails if the fix ever regresses to trusting the
    /// caller's guess.
    fn check_tape_contact_already_sealed_when_identity_matches_and_the_caller_probes_elsewhere() {
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 6),
        );
        let seal_bytes = fixture_seal(CONTACT_LABEL, 5, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        put_file(&mut store, 5, seal_padded);

        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(7));
        match outcome {
            ContactOutcome::AlreadySealed { seal_position } => assert_eq!(seal_position, 5),
            other => panic!(
                "a sealed tape whose identity MATCHES must refuse (ADR-0003); \
                 the caller's own seal_position must not be the only probe. got {other:?}"
            ),
        }
    }

    #[test]
    /// The same hole with `seal_position: None` -- no caller probe at all.
    fn check_tape_contact_already_sealed_when_identity_matches_and_no_caller_probe() {
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 6),
        );
        let seal_bytes = fixture_seal(CONTACT_LABEL, 5, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        put_file(&mut store, 5, seal_padded);

        match check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None) {
            ContactOutcome::AlreadySealed { seal_position } => assert_eq!(seal_position, 5),
            other => panic!("expected AlreadySealed with no caller probe, got {other:?}"),
        }
    }

    #[test]
    fn check_tape_contact_already_sealed_wins_over_identity_mismatch_on_a_foreign_tape() {
        // THE dangerous scenario the issue exists for: a wrong cartridge
        // loaded, holding a DIFFERENT, already-sealed volume. The caller's
        // `seal_position` argument is a position in the CALLER's own
        // not-yet-written layout (or, for `volume_init`, `None` — no layout
        // at all yet) — it has no relationship to where a FOREIGN tape's
        // real seal marker actually sits. If `check_tape_contact` only ever
        // consulted the caller's own `seal_position`, a foreign sealed tape
        // would present as a plain `IdentityMismatch` — which `--force`
        // (write.rs's `decide_fresh_write_contact`) is allowed to override —
        // silently permitting exactly the destructive overwrite ADR-0003
        // forbids. The fix: when identity mismatches, ALSO probe the
        // foreign tape's OWN self-reported `[layout].seal_marker` position
        // (`format::parse_id_thunk_layout_pointers`) before concluding
        // IdentityMismatch. Deliberately passes a caller `seal_position`
        // (7) that does NOT match the foreign tape's real seal position (5)
        // — proving the self-report, not the caller's guess, is what finds
        // it.
        let mut store = MemStore::new(BS as usize);
        put_file(
            &mut store,
            0,
            contact_id_thunk_bytes("WRONGVOL", "00000000-0000-0000-0000-000000000000", 6),
        );
        let seal_bytes = fixture_seal("WRONGVOL", 5, "deadbeef");
        let mut seal_padded = seal_bytes;
        seal_padded.resize(BS as usize, 0);
        put_file(&mut store, 5, seal_padded);

        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(7));
        match outcome {
            ContactOutcome::AlreadySealed { seal_position } => assert_eq!(seal_position, 5),
            other => panic!(
                "expected AlreadySealed (foreign tape's own self-reported position), got {other:?}"
            ),
        }
    }

    #[test]
    fn check_tape_contact_blank_when_seal_position_given_but_nothing_recorded_there() {
        // An unsealed tape has nothing readable at the (hypothetical) seal
        // position — a read failure there is the expected, safe case, not
        // an error (mirrors `resume_checking`'s own comment on this exact
        // point).
        let mut store = MemStore::new(BS as usize);
        let outcome = check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(5));
        assert_eq!(outcome, ContactOutcome::Blank);
    }

    // --- issue #460: a seal position that will not read ------------------

    /// A `MemStore` whose read at `bad` fails (a drive error, not the end
    /// of the tape), the way [`SealReadFails`] does -- but only reads are
    /// refused; nothing here ever writes.
    fn unreadable_at(mut store: MemStore, bad: u32) -> impl Store {
        struct Bad(MemStore, u32);
        impl Store for Bad {
            crate::delegate_store!(0: capacity, execute, reposition_for_resume, blank_at_bot, eod_at_or_before, early_warning, files_on_medium);
            fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
                if position == self.1 {
                    return Err(TapectlError::TapeIo("read: Input/output error".to_string()));
                }
                self.0.read_file(position, sink)
            }
        }
        store.syncs.resize(store.files.len(), false);
        Bad(store, bad)
    }

    #[test]
    fn check_tape_contact_an_unreadable_seal_pointer_is_its_own_finding() {
        // File 0 matches, its pointer is 5, and file 5 is there but does
        // not read: neither `Matches` nor `AlreadySealed`.
        let mut mem = MemStore::new(BS as usize);
        put_file(
            &mut mem,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 6),
        );
        put_file(&mut mem, 5, vec![0u8; BS as usize]);
        let mut store = unreadable_at(mem, 5);
        for seal_position in [None, Some(5), Some(7)] {
            match check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, seal_position) {
                ContactOutcome::SealUnreadable { position, error } => {
                    assert_eq!(position, 5, "{seal_position:?}");
                    assert!(error.contains("Input/output error"), "{error}");
                }
                other => panic!("{seal_position:?}: expected SealUnreadable, got {other:?}"),
            }
        }
    }

    #[test]
    fn check_tape_contact_an_unreadable_seal_pointer_wins_over_a_foreign_identity() {
        // The foreign File 0 would be an `IdentityMismatch`, which --force
        // overrides; its seal not reading must not be that.
        let mut mem = MemStore::new(BS as usize);
        put_file(
            &mut mem,
            0,
            contact_id_thunk_bytes("WRONGVOL", "00000000-0000-0000-0000-000000000000", 6),
        );
        put_file(&mut mem, 5, vec![0u8; BS as usize]);
        let mut store = unreadable_at(mem, 5);
        assert_eq!(
            check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None),
            ContactOutcome::SealUnreadable {
                position: 5,
                error: "tape I/O error: read: Input/output error".to_string()
            }
        );
    }

    #[test]
    fn check_tape_contact_an_unreadable_caller_position_is_its_own_finding() {
        // The pointer (7) is past the end of what is recorded -- absent --
        // and the caller's own position (3) is there and will not read.
        let mut mem = MemStore::new(BS as usize);
        put_file(
            &mut mem,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 8),
        );
        put_file(&mut mem, 3, vec![0u8; BS as usize]);
        let mut store = unreadable_at(mem, 3);
        match check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(3)) {
            ContactOutcome::SealUnreadable { position, .. } => assert_eq!(position, 3),
            other => panic!("expected SealUnreadable, got {other:?}"),
        }
        // Past the end of what is recorded it is still no seal at all.
        let mut mem = MemStore::new(BS as usize);
        put_file(
            &mut mem,
            0,
            contact_id_thunk_bytes(CONTACT_LABEL, CONTACT_UUID, 8),
        );
        assert_eq!(
            check_tape_contact(&mut mem, CONTACT_LABEL, CONTACT_UUID, Some(3)),
            ContactOutcome::Matches
        );
    }

    // --- issue #113: the beginning-of-tape park hook ---------------------

    /// The property the mhvtl gate's BOT arm depends on: with a park marker
    /// supplied, `execute` stops at exactly the beginning-of-tape state —
    /// session planned, **nothing written** — announces itself by creating
    /// the marker, and comes back `Interrupted`.
    ///
    /// Deterministic with no sleeps and no threads: `is_interrupted` is
    /// `|| marker.exists()`, and the hook itself creates that file, so the
    /// park loop observes the interrupt on its very first poll. That is the
    /// same ordering the gate produces with a real signal, minus the race.
    #[test]
    fn park_hook_stops_at_bot_with_nothing_written_and_reports_interrupted() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let tmp = TempDir::new().unwrap();
        let marker = tmp.path().join("parked");

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        let marker_for_check = marker.clone();
        let outcome = run_entries(
            &f.conn,
            &mut store,
            planned.built,
            planned.volume_id,
            planned.write_ids,
            planned.slice_write_id,
            0,
            &mut || marker_for_check.exists(),
            Some(marker.to_string_lossy().into_owned()),
            None,
        )
        .expect("a parked execute must not error");

        assert!(
            matches!(outcome, ExecuteOutcome::Interrupted(_)),
            "the park hook must yield Interrupted, not Ready"
        );
        assert!(
            marker.exists(),
            "the hook must announce readiness by creating the marker — the gate \
             waits on this file instead of guessing at timing"
        );

        // The whole point of the BOT arm: zero entries confirmed. If the hook
        // let even one through, the arm becomes a duplicate of resume_midwrite.
        let written: i64 = f
            .conn
            .query_row(
                "SELECT COUNT(*) FROM write_positions WHERE status = 'written'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            written, 0,
            "parking after plan() must confirm NOTHING; got {written} written positions"
        );
    }

    /// The production-safety guarantee: with no marker supplied — which is
    /// what `park_marker_from_env()` returns whenever the variable is unset —
    /// not one branch of the hook is taken and the write proceeds normally.
    /// This is the assertion that keeps a test hook on the production write
    /// path defensible.
    #[test]
    fn without_a_park_marker_the_hook_is_entirely_inert() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);

        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();

        let outcome = run_entries(
            &f.conn,
            &mut store,
            planned.built,
            planned.volume_id,
            planned.write_ids,
            planned.slice_write_id,
            0,
            &mut || false,
            None,
            None,
        )
        .expect("execute should not error");

        assert!(
            matches!(outcome, ExecuteOutcome::Ready(_)),
            "with no park marker the session must run to Ready exactly as before"
        );
    }

    // --- issue #280: resume adopts an aborted, sealed, cleared session -----
    //
    // ADR-0012's 2026-09-23 amendment (Option 2). The state: confirm's
    // Quarantined arm left `sealed_at` set, `observed_condition =
    // 'quarantined'`, `status = 'initialized'` and every `writes` row
    // `aborted`; a later clean FULL verify cleared the condition. Resume must
    // adopt it and re-enter confirm, never write or seal, and refuse naming
    // the first unmet condition otherwise.

    /// A fixture that has been through execute + seal, with its rows left by
    /// one of the two sealed-then-aborted paths. `store` is the (healed)
    /// tape as it now reads.
    struct SealedAborted {
        conn: Connection,
        keys: KeyAvailability,
        volume_id: i64,
        store: MemStore,
        _slices_dir: TempDir,
        _session_dir: TempDir,
    }

    const ADOPT_TEST_DEVICE: &str = "/nonexistent/tapectl-pm280-resume-test-nst";

    /// Execute and seal on a MemStore, recording `sealed_at` exactly as
    /// `write::finish_session` does, with the volume `initialized` as a real
    /// write target is. Returns the pending confirm and the slice position.
    fn sealed_pending_on_initialized_volume(f: Fixture) -> (SealedPending, SealedAborted, usize) {
        f.conn
            .execute(
                "UPDATE volumes SET status = 'initialized' WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned
            .execute_checking(&f.conn, &mut store, || false)
            .unwrap()
        {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path MemStore run"),
        };
        let sealed_pending = ready.seal(&mut store).expect("seal should succeed");
        f.conn
            .execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let slice_position = sealed_pending
            .built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .expect("fixture layout always has at least one slice entry");
        (
            sealed_pending,
            SealedAborted {
                conn: f.conn,
                keys: f.keys,
                volume_id: f.volume_id,
                store,
                _slices_dir: f._slices_dir,
                _session_dir: f._session_dir,
            },
            slice_position,
        )
    }

    /// Move every abort-recording event of this volume `ago` into the past
    /// (an SQLite modifier such as `'-1 hour'`), so a verify recorded now is
    /// unambiguously later — `datetime('now')` has one-second resolution.
    fn backdate_abort_events(conn: &Connection, volume_id: i64, ago: &str) {
        let n = conn
            .execute(
                "UPDATE events SET timestamp = datetime('now', ?2)
                 WHERE entity_type = 'volume' AND entity_id = ?1
                   AND action IN ('write_aborted', 'write_quarantined')",
                params![volume_id, ago],
            )
            .unwrap();
        assert!(n > 0, "fixture premise: an abort event was recorded");
    }

    /// State (B) of issue #280: a medium-proving confirm failure
    /// (Quarantined — `writes` aborted, condition quarantined, and the
    /// `write_quarantined` event, all recorded by confirm itself since issue
    /// #324), an hour ago; then the tape reads clean again.
    fn quarantined_by_confirm() -> SealedAborted {
        let (pending, mut sa, slice_position) =
            sealed_pending_on_initialized_volume(make_fixture());
        let good = sa.store.files[slice_position].clone();
        sa.store.files[slice_position][0] ^= 0xFF;
        match pending
            .confirm(&sa.conn, &mut sa.store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Quarantined(_) => {}
            _ => panic!("fixture premise: a flipped content byte quarantines"),
        }
        // No explicit event write here (issue #324): confirm recorded it,
        // and `backdate_abort_events`'s `n > 0` is the positive control.
        backdate_abort_events(&sa.conn, sa.volume_id, "-1 hour");
        sa.store.files[slice_position] = good;
        sa
    }

    fn quarantine_event_count(conn: &Connection, volume_id: i64) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM events
             WHERE entity_type = 'volume' AND entity_id = ?1 AND action = 'write_quarantined'",
            params![volume_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Issue #324: confirm's Quarantined arm records its own abort — the
    /// `write_quarantined` event lands with `writes.status = 'aborted'`,
    /// with no second call from the caller. Before the fix it was written
    /// later, by `quarantine::log_quarantine`, so a crash between the two left
    /// `adopt_aborted` with no recorded abort to be later than, forever.
    #[test]
    fn confirm_quarantine_records_its_abort_event_with_the_status_change() {
        let (pending, mut sa, slice_position) =
            sealed_pending_on_initialized_volume(make_fixture());
        sa.store.files[slice_position][0] ^= 0xFF;
        let q = match pending
            .confirm(&sa.conn, &mut sa.store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Quarantined(q) => q,
            _ => panic!("fixture premise: a flipped content byte quarantines"),
        };

        // Exactly the time `adopt_aborted` reads, from nothing but confirm.
        assert!(
            recorded_abort_time(&sa.conn, sa.volume_id)
                .unwrap()
                .is_some(),
            "confirm's Quarantined arm must record the abort itself"
        );
        assert_eq!(quarantine_event_count(&sa.conn, sa.volume_id), 1);
        // The row shape `report events` renders (cli/report.rs pins it):
        // reason in `new_value`, no `field`, no `details`.
        let (field, new_value, details): (Option<String>, Option<String>, Option<String>) = sa
            .conn
            .query_row(
                "SELECT field, new_value, details FROM events
                 WHERE entity_id = ?1 AND action = 'write_quarantined'",
                params![sa.volume_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(field, None);
        assert_eq!(details, None);
        assert_eq!(
            new_value.as_deref(),
            Some(super::super::quarantine::describe_quarantine(&q.reason).as_str())
        );
        // No event without its status, and no status without its event.
        let statuses: Vec<String> = sa
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![sa.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!statuses.is_empty() && statuses.iter().all(|s| s == "aborted"));
    }

    /// Issue #324, the atomicity half: if the event insert fails, neither
    /// the status change nor the event lands. The failure is injected with
    /// an SQLite trigger that aborts exactly the `write_quarantined` insert
    /// — no code seam — so a pre-fix confirm (status first, event never
    /// attempted inside it) leaves `aborted` rows and no event: red.
    #[test]
    fn confirm_quarantine_rolls_back_status_and_event_together() {
        let (pending, mut sa, slice_position) =
            sealed_pending_on_initialized_volume(make_fixture());
        let statuses_before: Vec<String> = sa
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1 ORDER BY id")
            .unwrap()
            .query_map(params![sa.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !statuses_before.is_empty() && statuses_before.iter().all(|s| s != "aborted"),
            "fixture premise: {statuses_before:?}"
        );
        sa.conn
            .execute_batch(
                "CREATE TEMP TRIGGER inject_quarantine_event_failure
                 BEFORE INSERT ON events WHEN NEW.action = 'write_quarantined'
                 BEGIN SELECT RAISE(ABORT, 'injected: write_quarantined insert failed'); END;",
            )
            .unwrap();
        sa.store.files[slice_position][0] ^= 0xFF;

        let result = pending.confirm(&sa.conn, &mut sa.store, Tier::Integrity);
        assert!(
            result.is_err(),
            "the injected event failure must surface, not be swallowed"
        );

        let statuses_after: Vec<String> = sa
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1 ORDER BY id")
            .unwrap()
            .query_map(params![sa.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(statuses_after, statuses_before, "status must roll back");
        let condition: String = sa
            .conn
            .query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![sa.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(condition, "ok", "condition must roll back with the status");
        assert_eq!(quarantine_event_count(&sa.conn, sa.volume_id), 0);
    }

    /// The other sealed-then-aborted path: an Inconclusive confirm (rows
    /// `interrupted`, condition never touched), then the operator's own
    /// `volume abort` — an hour ago. The tape reads clean again.
    fn operator_aborted_after_inconclusive() -> SealedAborted {
        let (pending, mut sa, slice_position) =
            sealed_pending_on_initialized_volume(make_fixture());
        let good = sa.store.files[slice_position].clone();
        sa.store.files[slice_position].truncate(5);
        match pending
            .confirm(&sa.conn, &mut sa.store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Inconclusive(_) => {}
            _ => panic!("fixture premise: a short read is Inconclusive"),
        }
        super::super::write::volume_abort(&sa.conn, "SESSTEST", true).unwrap();
        backdate_abort_events(&sa.conn, sa.volume_id, "-1 hour");
        sa.store.files[slice_position] = good;
        sa
    }

    /// A clean FULL verify, through the production verify path
    /// (`verify::volume_verify_with_store`), recorded now.
    fn run_clean_full_verify(sa: &mut SealedAborted) {
        let config = crate::config::Config::default();
        let report = super::super::verify::volume_verify_with_store(
            &sa.conn,
            &mut sa.store,
            "SESSTEST",
            sa.volume_id,
            BS as usize,
            Tier::Integrity,
            crate::tape::contact::ContactSite::new(
                &config,
                crate::tape::contact::Operation::VolumeVerify,
                ADOPT_TEST_DEVICE,
                crate::tape::contact::Medium::NoBackend,
            ),
        )
        .expect("verify should run against the MemStore");
        assert_eq!(
            report.failed, 0,
            "fixture premise: the healed tape verifies clean"
        );
    }

    fn insert_verify(sa: &SealedAborted, verify_type: &str, outcome: &str, started: &str) {
        sa.conn
            .execute(
                "INSERT INTO verification_sessions
                    (volume_id, started_at, completed_at, verify_type, outcome)
                 VALUES (?1, datetime('now', ?2), datetime('now', ?2), ?3, ?4)",
                params![sa.volume_id, started, verify_type, outcome],
            )
            .unwrap();
    }

    fn set_condition_ok(sa: &SealedAborted) {
        sa.conn
            .execute(
                "UPDATE volumes SET observed_condition = 'ok' WHERE id = ?1",
                params![sa.volume_id],
            )
            .unwrap();
    }

    /// THE headline: state (B), cleared by a clean full verify recorded after
    /// the abort, is adopted by resume, re-confirmed WITHOUT a single write
    /// or reposition (`NoWriteStore` panics on either), and a passing confirm
    /// — the only writer of `status = 'sealed'` — makes it count as a copy.
    ///
    /// Paired with the clean-clear message: on this exact fixture state the
    /// message's `resume_would_reconfirm` input is true and it names
    /// `tapectl volume resume SESSTEST`, and the resume it names succeeds.
    #[test]
    fn resume_adopts_an_aborted_sealed_session_after_a_clean_full_verify_and_seals_it() {
        let mut sa = quarantined_by_confirm();
        run_clean_full_verify(&mut sa);

        let condition: String = sa
            .conn
            .query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![sa.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            condition, "ok",
            "the clean full verify cleared the condition"
        );
        assert!(
            !crate::policy::coverage::counts_as_copy(&sa.conn, "SESSTEST").unwrap(),
            "precondition: not a copy until confirm passes"
        );
        assert_eq!(
            resume_admission(&sa.conn, sa.volume_id).unwrap(),
            ResumeAdmission::Aborted(AbortedAdoption::Adoptable)
        );
        assert!(resume_would_reconfirm(&sa.conn, sa.volume_id).unwrap());
        let msg = crate::cli::volume::clean_clear_message(
            "SESSTEST",
            "quarantined",
            "initialized",
            crate::cli::volume::CleanClearFacts {
                sealed_at_set: true,
                counts_as_copy: false,
                resume_would_reconfirm: resume_would_reconfirm(&sa.conn, sa.volume_id).unwrap(),
            },
        );
        assert!(
            msg.contains("tapectl volume resume SESSTEST"),
            "the clean-clear message must name the resume that works: {msg}"
        );

        // `rehydrate` is unchanged: it still adopts only `interrupted` rows.
        assert!(InterruptedSession::rehydrate(&sa.conn, sa.volume_id)
            .unwrap()
            .is_none());
        let adopted = InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .expect("an aborted, sealed, cleared session must be adoptable");

        let tape_before = sa.store.files.clone();
        let mut store = NoWriteStore(std::mem::replace(&mut sa.store, MemStore::new(BS as usize)));
        let pending = match adopted
            .resume_checking(&sa.conn, &sa.keys, SliceCheck::Size, &mut store, || false)
            .expect("resume must not error, and must not write via NoWriteStore")
        {
            ResumeOutcome::Confirming(p) => p,
            ResumeOutcome::Ready(_) => panic!("an adopted sealed session must never reach Ready"),
            ResumeOutcome::Quarantined(q) => panic!("expected Confirming, got {:?}", q.reason),
            ResumeOutcome::Interrupted(_) => panic!("expected Confirming, got Interrupted"),
            ResumeOutcome::Aborted(a) => panic!("expected Confirming, got Aborted: {}", a.reason),
        };
        match pending
            .confirm(&sa.conn, &mut store, Tier::Integrity)
            .expect("confirm must not error")
        {
            ConfirmOutcome::Sealed(s) => assert_eq!(s.label, "SESSTEST"),
            ConfirmOutcome::Quarantined(q) => panic!("expected Sealed, got {:?}", q.reason),
            ConfirmOutcome::Inconclusive(i) => {
                panic!(
                    "expected Sealed, got Inconclusive: {:?}",
                    i.evidence.mismatches
                )
            }
        }
        assert_eq!(
            store.0.files, tape_before,
            "the tape must be byte-identical: nothing written, nothing re-sealed"
        );

        let status: String = sa
            .conn
            .query_row(
                "SELECT status FROM volumes WHERE id = ?1",
                params![sa.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "sealed");
        let rows: Vec<(String, Option<String>)> = sa
            .conn
            .prepare("SELECT status, completed_at FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![sa.volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!rows.is_empty());
        assert!(
            rows.iter().all(|(s, c)| s == "completed" && c.is_some()),
            "a passing confirm leaves the rows exactly as a normal one does: {rows:?}"
        );
        assert!(
            crate::policy::coverage::counts_as_copy(&sa.conn, "SESSTEST").unwrap(),
            "after the passing confirm the volume counts as a copy"
        );
    }

    /// An adopted session whose frozen inputs are missing fails
    /// revalidation without writing, and the message must not claim the
    /// rows are `interrupted` or name `volume abort` (which refuses an
    /// already-aborted session) — the #292 shape.
    #[test]
    fn adopted_session_revalidation_failure_names_no_refusing_command() {
        let mut sa = quarantined_by_confirm();
        run_clean_full_verify(&mut sa);
        let adopted = InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .expect("fixture premise: adoptable");
        // The operator's `stage clean --force`: the frozen slices are gone.
        let slice = adopted
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::Slice { .. }))
            .and_then(|e| match &e.source {
                ContentSource::Staged(p) => Some(p.clone()),
                _ => None,
            })
            .expect("fixture layout carries a staged slice");
        std::fs::remove_file(&slice).unwrap();

        let mut store = NoWriteStore(std::mem::replace(&mut sa.store, MemStore::new(BS as usize)));
        let msg =
            match adopted
                .resume_checking(&sa.conn, &sa.keys, SliceCheck::Size, &mut store, || false)
            {
                Err(e) => e.to_string(),
                Ok(_) => panic!("revalidation must fail with a staged slice gone"),
            };
        assert!(msg.contains("revalidation failed"), "{msg}");
        assert!(!msg.contains("volume abort"), "{msg}");
        assert!(!msg.contains("`interrupted` state"), "{msg}");
        assert!(msg.contains("stay `aborted`"), "{msg}");
    }

    /// #649 P5 on an adopted `aborted` session (#280, ADR-0012 item 345):
    /// its seal at the planned position now states a feature this tapectl
    /// does not know. The resume refuses in the readers' words, and the
    /// message names the state the session is really in: its `writes` rows
    /// are `aborted`, never `interrupted`. Nothing is written or recorded.
    #[test]
    fn adopted_session_refusing_a_seal_it_must_not_interpret_says_its_rows_stay_aborted() {
        let mut sa = quarantined_by_confirm();
        run_clean_full_verify(&mut sa);
        let adopted = InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .expect("fixture premise: adoptable");
        let seal_pos = adopted
            .built
            .layout
            .entries
            .iter()
            .find(|e| matches!(e.kind, ZoneKind::SealMarker))
            .expect("layout has a seal marker")
            .position as usize;
        // The same length, so the file's blocks are unchanged.
        let text = String::from_utf8_lossy(&sa.store.files[seal_pos]).into_owned();
        assert!(text.contains("requires = [\"mlkem768x25519\"]"), "{text}");
        let text = text.replacen(
            "requires = [\"mlkem768x25519\"]",
            "requires = [\"future-feature\"]",
            1,
        );
        assert_eq!(text.len(), sa.store.files[seal_pos].len());
        sa.store.files[seal_pos] = text.into_bytes();
        let why = format::parse_seal_marker(&String::from_utf8_lossy(&sa.store.files[seal_pos]))
            .expect("the seal parses, to be refused by name")
            .refusal()
            .expect("this tapectl must not interpret it");

        let mut store = NoWriteStore(std::mem::replace(&mut sa.store, MemStore::new(BS as usize)));
        let msg =
            match adopted
                .resume_checking(&sa.conn, &sa.keys, SliceCheck::Size, &mut store, || false)
            {
                Err(e) => e.to_string(),
                Ok(ResumeOutcome::Confirming(_)) => {
                    panic!("expected the resume to refuse, got Confirming")
                }
                Ok(ResumeOutcome::Quarantined(q)) => {
                    panic!(
                        "expected the resume to refuse, got Quarantined: {:?}",
                        q.reason
                    )
                }
                Ok(_) => panic!("expected the resume to refuse"),
            };
        assert_eq!(
            msg,
            format!(
                "volume resume: {why}. Nothing was written; the session's `writes` rows stay \
                 `aborted` and the sealed cartridge is untouched."
            )
        );
        let condition: String = sa
            .conn
            .query_row(
                "SELECT observed_condition FROM volumes WHERE id = ?1",
                params![sa.volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(condition, "ok", "a refusal is no quarantine");
        let statuses: Vec<String> = sa
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![sa.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!statuses.is_empty());
        assert!(statuses.iter().all(|s| s == "aborted"), "{statuses:?}");
    }

    /// Condition 1: the seal is RECORDED, never inferred. With `sealed_at`
    /// NULL, everything else in place, there is nothing sealed to re-confirm.
    #[test]
    fn adoption_refused_when_the_seal_is_not_recorded() {
        let mut sa = quarantined_by_confirm();
        run_clean_full_verify(&mut sa);
        sa.conn
            .execute(
                "UPDATE volumes SET sealed_at = NULL WHERE id = ?1",
                params![sa.volume_id],
            )
            .unwrap();
        assert_eq!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NotSealed
        );
        assert!(InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .is_none());
        assert!(!resume_would_reconfirm(&sa.conn, sa.volume_id).unwrap());
    }

    /// Condition 2, first half: still quarantined (no verify has cleared it).
    #[test]
    fn adoption_refused_while_the_condition_is_still_quarantined() {
        let sa = quarantined_by_confirm();
        assert_eq!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::ConditionNotOk {
                condition: "quarantined".to_string()
            }
        );
        assert!(InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .is_none());
    }

    /// Condition 2: `observed_condition = 'ok'` alone is not evidence. An
    /// operator's `volume abort` of a sealed Inconclusive session leaves the
    /// condition `ok` without any verify having cleared anything.
    #[test]
    fn adoption_refused_for_an_operator_abort_with_no_later_verify() {
        let sa = operator_aborted_after_inconclusive();
        assert!(matches!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NoCleanFullVerifyAfterAbort { .. }
        ));
        assert!(InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .is_none());
        assert!(!resume_would_reconfirm(&sa.conn, sa.volume_id).unwrap());
    }

    /// A passing full verify recorded BEFORE the abort is not evidence about
    /// the medium after it.
    #[test]
    fn adoption_refused_when_the_passing_verify_predates_the_abort() {
        let sa = operator_aborted_after_inconclusive();
        insert_verify(&sa, "full", "passed", "-2 hours");
        assert!(matches!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NoCleanFullVerifyAfterAbort { .. }
        ));
    }

    /// A quick verify checks the map, not the bytes (the 2026-09-18
    /// amendment), so it never counts.
    #[test]
    fn adoption_refused_when_the_later_verify_is_only_quick() {
        let sa = quarantined_by_confirm();
        set_condition_ok(&sa);
        insert_verify(&sa, "quick", "passed", "+0 seconds");
        assert!(matches!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NoCleanFullVerifyAfterAbort { .. }
        ));
    }

    /// A failed full verify after the abort is not a clean one.
    #[test]
    fn adoption_refused_when_the_later_full_verify_failed() {
        let sa = quarantined_by_confirm();
        set_condition_ok(&sa);
        insert_verify(&sa, "full", "failed", "+0 seconds");
        assert!(matches!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NoCleanFullVerifyAfterAbort { .. }
        ));
    }

    /// With no recorded abort time there is nothing for the verify to be
    /// later than, and the answer is refused rather than inferred.
    #[test]
    fn adoption_refused_when_no_abort_is_recorded() {
        let mut sa = quarantined_by_confirm();
        run_clean_full_verify(&mut sa);
        sa.conn
            .execute(
                "DELETE FROM events WHERE action IN ('write_aborted', 'write_quarantined')",
                [],
            )
            .unwrap();
        assert_eq!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::NoRecordedAbort
        );
    }

    /// Positive control for the refusals above: the SAME operator-abort
    /// fixture with a passing full verify strictly after the abort meets
    /// every condition the amendment states, so the refusals above are
    /// refused by the verify's timing/type/outcome and not by the fixture.
    #[test]
    fn operator_abort_then_a_later_clean_full_verify_is_adoptable() {
        let mut sa = operator_aborted_after_inconclusive();
        run_clean_full_verify(&mut sa);
        assert_eq!(
            aborted_adoption(&sa.conn, sa.volume_id).unwrap(),
            AbortedAdoption::Adoptable
        );
        assert!(InterruptedSession::adopt_aborted(&sa.conn, sa.volume_id)
            .unwrap()
            .is_some());
    }

    /// An aborted session that never sealed is still never adopted — the
    /// pre-#280 behaviour for every aborted session, kept for this one.
    #[test]
    fn an_unsealed_aborted_session_is_never_adopted() {
        let f = make_fixture();
        f.conn
            .execute(
                "UPDATE volumes SET status = 'initialized' WHERE id = ?1",
                params![f.volume_id],
            )
            .unwrap();
        let mut store = MemStore::new(BS as usize);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let _interrupted = planned
            .execute_checking(&f.conn, &mut store, || true)
            .unwrap();
        crate::volume::write::volume_abort(&f.conn, "SESSTEST", true).unwrap();
        assert_eq!(
            resume_admission(&f.conn, f.volume_id).unwrap(),
            ResumeAdmission::Aborted(AbortedAdoption::NotSealed)
        );
        assert!(InterruptedSession::adopt_aborted(&f.conn, f.volume_id)
            .unwrap()
            .is_none());
    }

    /// `park_marker_from_env` is the single boundary where the variable is
    /// read (never inside `run_entries`), so that no test has to mutate
    /// process-global environment state to exercise the hook — doing so
    /// would leak into every other test running in parallel in this binary,
    /// which is the very nondeterminism #113 removes.
    #[test]
    fn park_marker_is_absent_by_default() {
        assert!(
            park_marker_from_env().is_none(),
            "TAPECTL_TEST_PAUSE_AFTER_PLAN must not be set in the test environment; \
             if this fails, something is exporting it and every write is parking"
        );
    }

    /// Issue #357: the conflicting session directories are listed plainly,
    /// not as Rust's `{:?}` of a Vec (`["/a", "/b"]`).
    #[test]
    fn session_dirs_disagree_lists_the_directories_in_words() {
        let msg = InterruptedSession::session_dirs_disagree(
            "L6-0007",
            "interrupted",
            &["/scratch/session-a", "/scratch/session-b"],
        )
        .to_string();
        assert!(
            msg.contains(
                "name 2 different session directories \
                 (/scratch/session-a, /scratch/session-b)"
            ),
            "{msg}"
        );
        assert!(
            !msg.contains('[') && !msg.contains("\"/scratch"),
            "no Debug rendering of the directory list: {msg}"
        );
    }

    // ── issue #390: the write pipeline under the execute loop ──

    /// Each `execute` call's outcome, in order, over a `MemStore` — and, on
    /// the call `fail_on` names, a store error after taking `take` bytes
    /// (a full medium mid-file).
    struct Recording {
        inner: MemStore,
        calls: Vec<std::result::Result<u64, String>>,
        fail_on: Option<(usize, usize)>,
        /// The error a `fail_on` call returns: a full medium unless set to
        /// a plain drive error (issue #408).
        fail_eio: bool,
    }

    impl Recording {
        fn new() -> Self {
            Self {
                inner: MemStore::new(BS as usize),
                calls: Vec::new(),
                fail_on: None,
                fail_eio: false,
            }
        }
    }

    impl Store for Recording {
        crate::delegate_store!(inner: capacity, read_file, reposition_for_resume, eod_at_or_before, early_warning, files_on_medium);
        fn execute(&mut self, src: &mut dyn std::io::Read, len: u64, sync: bool) -> Result<u64> {
            let result = match self.fail_on {
                Some((call, take)) if call == self.calls.len() => {
                    let mut some = vec![0u8; take];
                    src.read_exact(&mut some).unwrap();
                    Err(if self.fail_eio {
                        TapectlError::TapeIo("write: Input/output error (os error 5)".into())
                    } else {
                        TapectlError::MediumFull(
                            "write: No space left on device (os error 28)".into(),
                        )
                    })
                }
                _ => self.inner.execute(src, len, sync),
            };
            self.calls
                .push(result.as_ref().map(|n| *n).map_err(|e| e.to_string()));
            result
        }
    }

    fn slice_position(f: &Fixture, slice_id: i64) -> usize {
        f.built
            .layout
            .entries
            .iter()
            .position(|e| matches!(e.kind, ZoneKind::Slice { stage_slice_id } if stage_slice_id == slice_id))
            .unwrap()
    }

    /// Byte-identical output: every entry the pipelined execute hands the
    /// store is its source file's bytes, block-padded — checked against the
    /// files on disk, not against another run of the same code. The write
    /// phase counts exactly the entries' true sizes, on the session's own
    /// thread, and the session log names each file with its waits.
    #[test]
    fn every_entry_reaches_the_store_byte_identical_to_its_source() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let sources: Vec<(usize, Vec<u8>)> = f
            .built
            .layout
            .entries
            .iter()
            .filter(|e| !matches!(e.kind, ZoneKind::SealMarker))
            .map(|e| {
                (
                    e.position as usize,
                    std::fs::read(entry_path(e).unwrap()).unwrap(),
                )
            })
            .collect();
        let true_total: u64 = sources.iter().map(|(_, b)| b.len() as u64).sum();

        let logs = TempDir::new().unwrap();
        let session = crate::progress::start_session(
            Some(logs.path()),
            "volume write",
            crate::progress::Display::Off,
            false,
        );
        let log_path = session.log_path().unwrap().to_path_buf();
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready"),
        };
        let phases = crate::progress::drain();
        drop(session);

        assert_eq!(store.files.len(), sources.len());
        for (position, bytes) in &sources {
            let mut want = bytes.clone();
            want.resize(bytes.len().div_ceil(BS as usize) * BS as usize, 0);
            assert!(
                store.files[*position] == want,
                "file {position} differs from its source"
            );
        }
        let write = phases.iter().find(|p| p.phase == "write").unwrap();
        assert_eq!(write.bytes, Some(true_total), "every true byte, once");
        let log = std::fs::read_to_string(log_path).unwrap();
        assert_eq!(
            log.matches("; tape waited ").count(),
            sources.len(),
            "one line per file names its waits:\n{log}"
        );
        drop(ready);
    }

    /// Tri-layer L2 since #390: the rotted slice never completes at the
    /// store — its `execute` ends in an error, so neither its last block nor
    /// its filemark is written, and MemStore records nothing for it — while
    /// the abort reason, the `writes` rows and the slice's cursor row (with
    /// the hash the bytes actually have) are exactly what they always were.
    #[test]
    fn an_l2_mismatch_never_reaches_the_files_filemark() {
        let f = make_fixture();
        let mut store = Recording::new();
        let slice = &f.units[0].slices[0];
        let position = slice_position(&f, slice.slice_id);
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        rot_in_place(&slice.staging_path);
        let rotted_hash = format!(
            "{:x}",
            Sha256::digest(std::fs::read(&slice.staging_path).unwrap())
        );

        let aborted = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Aborted(a) => a,
            _ => panic!("L2 must abort"),
        };
        // The hashes, then (W3, ADR-0012 item 347 Q18) the slice named.
        let head = format!(
            "hash mismatch at position {position}: expected {}, got {rotted_hash}. \
             That file is slice 1 of ",
            slice.sha256_encrypted
        );
        assert!(aborted.reason.starts_with(&head), "{}", aborted.reason);
        assert_eq!(
            store.calls.len(),
            position + 1,
            "nothing after the rotted slice"
        );
        assert!(
            store.calls[..position].iter().all(|c| c.is_ok()),
            "{:?}",
            store.calls
        );
        let err = store.calls[position].as_ref().unwrap_err();
        assert!(err.contains("withheld"), "the store stopped short: {err}");
        assert_eq!(
            store.inner.files.len(),
            position,
            "the rotted slice was never completed on the medium"
        );
        let (wp_status, wp_hash): (String, Option<String>) = f
            .conn
            .query_row(
                "SELECT status, sha256_on_volume FROM write_positions WHERE stage_slice_id = ?1",
                params![slice.slice_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(wp_status, "failed");
        assert_eq!(wp_hash.as_deref(), Some(rotted_hash.as_str()));
        let statuses: Vec<String> = f
            .conn
            .prepare("SELECT status FROM writes WHERE volume_id = ?1")
            .unwrap()
            .query_map(params![f.volume_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(statuses, vec!["aborted".to_string()]);
    }

    /// A store error partway through a file (a full medium) is the same
    /// clean abort with the store's own message, as before #390 — and the
    /// call returns, so the pipeline's threads have been joined.
    #[test]
    fn a_store_error_mid_file_is_the_same_clean_abort() {
        let f = make_fixture();
        let mut store = Recording::new();
        let slice = &f.units[0].slices[0];
        let position = slice_position(&f, slice.slice_id);
        store.fail_on = Some((position, 10));
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let aborted = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Aborted(a) => a,
            _ => panic!("a store error must abort"),
        };
        assert_eq!(
            aborted.reason,
            format!(
                "execute failed at position {position}: {}",
                TapectlError::MediumFull("write: No space left on device (os error 28)".into())
            )
        );
        let (wp_status, wp_hash): (String, Option<String>) = f
            .conn
            .query_row(
                "SELECT status, sha256_on_volume FROM write_positions WHERE stage_slice_id = ?1",
                params![slice.slice_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((wp_status.as_str(), wp_hash), ("failed", None));
        assert_eq!(store.inner.files.len(), position);
    }

    /// A sealed volume `copy` whose completed write of `unit`'s stage set
    /// holds `slice`'s row: a copy `volume read-slices --from` brings that
    /// very row back from (item 350 Q44).
    fn sealed_copy_holding(conn: &Connection, unit: &BuildUnit, slice: &BuildSlice, copy: &str) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status, sealed_at)
             VALUES (?1, 'lto', 'lto8', 'LTO-6', 2500000000000, 'sealed', datetime('now'))",
            [copy],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![unit.stage_set_id, unit.snapshot_id, volume_id],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                          sha256_on_volume)
             VALUES (?1, ?2, '4', 'written', ?3)",
            params![write_id, slice.slice_id, slice.sha256_encrypted],
        )
        .unwrap();
    }

    /// ADR-0012 item 352 (Q51; extends item 350 Q44): a staged slice that
    /// rots after validate and mismatches on its FIRST send ends the session
    /// interrupted, not aborted, when a sealed copy holds that slice: its
    /// position stays pending, it stays marked, and the remedy is `volume
    /// read-slices --from` the copy, then `volume resume`. Positive control:
    /// with no sealed copy the abort stands (v2-open-questions §2.4).
    #[test]
    fn a_first_send_mismatch_of_a_slice_a_copy_holds_interrupts_and_names_read_back() {
        let run = |with_copy: bool| {
            let f = make_fixture();
            let mut store = MemStore::new(BS as usize);
            let slice = &f.units[0].slices[0];
            if with_copy {
                sealed_copy_holding(&f.conn, &f.units[0], slice, "COPY-1");
            }
            let label = f.built.layout.label.clone();
            let validated = f
                .built
                .into_validated(&f.keys, SliceCheck::Size, &mut store)
                .unwrap();
            let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
            rot_in_place(&slice.staging_path);
            let outcome = planned.execute(&f.conn, &mut store).unwrap();
            let statuses: Vec<String> = f
                .conn
                .prepare("SELECT status FROM writes WHERE volume_id = ?1")
                .unwrap()
                .query_map(params![f.volume_id], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let position: (String, Option<String>) = f
                .conn
                .query_row(
                    "SELECT status, sha256_on_volume FROM write_positions
                     WHERE stage_slice_id = ?1 AND write_id IN
                       (SELECT id FROM writes WHERE volume_id = ?2)",
                    params![slice.slice_id, f.volume_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let marked =
                crate::staging::marked_mismatch(&slice.staging_path, &slice.sha256_encrypted)
                    .is_some();
            (label, outcome, statuses, position, marked)
        };

        let (label, outcome, statuses, position, marked) = run(true);
        let ExecuteOutcome::Interrupted(i) = outcome else {
            panic!("a sealed copy holds the slice: the session is interrupted, not aborted");
        };
        let text = i.reason.clone().unwrap();
        let read_back = text
            .find("`tapectl volume read-slices unit-alpha --from COPY-1 --version 1`")
            .unwrap_or_else(|| panic!("names the read-back: {text}"));
        let resume = text
            .find(&format!("`tapectl volume resume {label}`"))
            .unwrap_or_else(|| panic!("names the resume: {text}"));
        assert!(read_back < resume, "{text}");
        for not in [
            "tapectl volume abort",
            "tapectl volume write",
            "stage clean",
        ] {
            assert!(!text.contains(not), "{not}: {text}");
        }
        assert!(text.starts_with("hash mismatch at position "), "{text}");
        assert!(statuses.iter().all(|s| s == "interrupted"), "{statuses:?}");
        assert_eq!(position, ("pending".to_string(), None));
        assert!(marked, "the slice stays marked");

        // Positive control: no sealed copy holds it, so the abort stands.
        let (_, outcome, statuses, position, marked) = run(false);
        let ExecuteOutcome::Aborted(a) = outcome else {
            panic!("no sealed copy holds the slice: the abort stands");
        };
        assert!(
            a.reason.starts_with("hash mismatch at position "),
            "{}",
            a.reason
        );
        assert!(!a.reason.contains("read-slices"), "{}", a.reason);
        assert!(statuses.iter().all(|s| s == "aborted"), "{statuses:?}");
        assert_eq!(position.0, "failed");
        assert!(marked);
    }

    // ── issue #397: the confirm after a write reads the seal without a long
    // locate. Driven over the REAL `TapeStore` on `tape::fake::FakeTape`,
    // which logs every motion, through the session's own seal -> confirm.

    use crate::store::TapeStore;
    use crate::tape::fake::{FakeTape, Op};

    /// Write this fixture's whole session (seal included) onto a fake tape,
    /// then clear the motion log: what is logged after this is the confirm.
    fn sealed_on_a_fake_tape(f: Fixture) -> (Connection, SealedPending, TapeStore, FakeTape, u32) {
        let (conn, pending, store, fake, seal, _dirs) = sealed_on_a_fake_tape_keeping_dirs(f);
        (conn, pending, store, fake, seal)
    }

    /// [`sealed_on_a_fake_tape`], handing back the fixture's staging and
    /// session directories too, for a test that goes on to `volume resume`
    /// (which reads the frozen layout from the session directory).
    #[allow(clippy::type_complexity)]
    fn sealed_on_a_fake_tape_keeping_dirs(
        f: Fixture,
    ) -> (
        Connection,
        SealedPending,
        TapeStore,
        FakeTape,
        u32,
        (tempfile::TempDir, tempfile::TempDir),
    ) {
        let seal = (f.built.layout.entries.len() - 1) as u32;
        let fake = FakeTape::with_files(Vec::new(), BS as usize);
        let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        let validated = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap();
        let planned = validated.plan(&f.conn, f.volume_id, &f.units).unwrap();
        let ready = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Ready(r) => r,
            _ => panic!("expected Ready on a happy-path fake-tape run"),
        };
        let pending = ready.seal(&mut store).unwrap();
        fake.clear_ops();
        (
            f.conn,
            pending,
            store,
            fake,
            seal,
            (f._slices_dir, f._session_dir),
        )
    }

    /// A full confirm straight after the seal: one rewind and one forward
    /// pass that reads the seal last — no locate out to the seal and back
    /// (before #397: rewind, space to the seal, read it, rewind again).
    #[test]
    fn a_full_confirm_right_after_the_seal_is_one_rewind_and_one_forward_pass() {
        let (conn, pending, mut store, fake, seal) = sealed_on_a_fake_tape(make_fixture());
        let outcome = pending.confirm(&conn, &mut store, Tier::Integrity).unwrap();
        assert!(matches!(outcome, ConfirmOutcome::Sealed(_)));
        let mut expected = vec![Op::Rewind];
        expected.extend((0..=seal).map(Op::Read));
        assert_eq!(fake.ops(), expected);
        assert_eq!(fake.rewinds(), 1);
        assert_eq!(fake.spaces(), 0, "no locate to the seal");
    }

    /// The quick confirm straight after the seal: File 3, then a relative
    /// forward space to the seal — one rewind (before #397: two).
    #[test]
    fn a_quick_confirm_right_after_the_seal_reads_file_3_then_the_seal() {
        let (conn, pending, mut store, fake, seal) = sealed_on_a_fake_tape(make_fixture());
        let outcome = pending.confirm(&conn, &mut store, Tier::Navigable).unwrap();
        assert!(matches!(outcome, ConfirmOutcome::Sealed(_)));
        assert_eq!(
            fake.ops(),
            vec![
                Op::Rewind,
                Op::Space(3),
                Op::Read(3),
                Op::Space(seal - 4),
                Op::Read(seal),
            ]
        );
    }

    // ── issue #410: an interrupted full confirm is continued by `volume
    // resume`, not redone.

    /// A `TapeStore` that has a signal arrive right after it reads `at`.
    struct SignalAfter {
        inner: TapeStore,
        at: u32,
    }

    impl Store for SignalAfter {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume, early_warning, eod_at_or_before, files_on_medium);
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            let r = self.inner.read_file(position, sink);
            if position == self.at {
                crate::signal::interrupt_this_thread(true);
            }
            r
        }
    }

    /// The acceptance test, through the catalog: a full confirm stopped by a
    /// signal after file k leaves its checkpoints, and the confirm `volume
    /// resume` re-enters reads File 3, the files after k and the seal —
    /// nothing before k — and seals with the counts an uninterrupted
    /// confirm records.
    #[test]
    fn a_resumed_full_confirm_reads_only_what_the_interrupted_one_had_not() {
        let f = make_fixture();
        let volume_id = f.volume_id;
        let keys = f.keys.clone();
        let (conn, pending, store, fake, seal, _dirs) = sealed_on_a_fake_tape_keeping_dirs(f);
        let k = 5;
        let mut stopping = SignalAfter {
            inner: store,
            at: k,
        };
        let r = pending.confirm(&conn, &mut stopping, Tier::Integrity);
        crate::signal::interrupt_this_thread(false);
        assert!(
            matches!(r, Err(TapectlError::Interrupted(_))),
            "the first confirm stops on the signal"
        );
        let checkpointed: Vec<u32> = conn
            .prepare("SELECT position FROM readback_checkpoints ORDER BY position")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(checkpointed, vec![0, 1, 2, 4, 5]);
        // ADR-0012 2026-10-07 item 1: date the reads, so the continued
        // readback's `started_at` can be checked against them below. A day
        // ago: inside any verify interval, and this volume's units name none.
        let read_at: String = conn
            .query_row("SELECT datetime('now', '-1 day')", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "UPDATE readback_checkpoints SET checked_at = ?1",
            params![read_at],
        )
        .unwrap();

        // What the startup sweep does for a process that stopped mid-confirm.
        conn.execute(
            "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
            params![volume_id],
        )
        .unwrap();
        let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
        let pending = match InterruptedSession::rehydrate(&conn, volume_id)
            .unwrap()
            .expect("resumable")
            .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Confirming(p) => p,
            _ => panic!("expected Confirming on this session's own sealed tape"),
        };
        fake.clear_ops();
        let outcome = pending.confirm(&conn, &mut store, Tier::Integrity).unwrap();
        assert!(matches!(outcome, ConfirmOutcome::Sealed(_)));

        let mut expected = vec![Op::Rewind, Op::Space(3), Op::Read(3), Op::Space(k + 1 - 4)];
        // The seal is not read again: this resume's contact check read it,
        // and confirm starts from those bytes (#403).
        expected.extend((k + 1..seal).map(Op::Read));
        assert_eq!(fake.ops(), expected, "nothing at or before k read again");

        let (outcome, checked, passed): (String, i64, i64) = conn
            .query_row(
                "SELECT outcome, slices_checked, slices_passed FROM verification_sessions
                 WHERE volume_id = ?1 ORDER BY id DESC LIMIT 1",
                params![volume_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(outcome, "passed");
        assert_eq!((checked, passed), ((seal + 1) as i64, (seal + 1) as i64));
        // ADR-0012 2026-10-07 item 1: a continued readback is dated from the
        // oldest read it carried, not from when the continuation began.
        let started_at: String = conn
            .query_row(
                "SELECT started_at FROM verification_sessions
                 WHERE volume_id = ?1 ORDER BY id DESC LIMIT 1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(started_at, read_at, "dated from its oldest checkpoint");
        // ADR-0012 2026-10-06 item 24: the continued readback read the
        // whole tape between its two runs, so the write was read back.
        let verified: bool = conn
            .query_row(
                "SELECT write_verified FROM writes WHERE volume_id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(verified, "a continued full readback that passes is one");
    }

    /// Only an INTERRUPTED readback is continued: one that finished — here
    /// with a failed (inconclusive) outcome — is read again from the start,
    /// so a drive cleaned in between reads everything.
    #[test]
    fn a_readback_that_finished_is_never_continued() {
        let f = make_fixture();
        let conn = &f.conn;
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'failed')",
            params![f.volume_id],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO readback_checkpoints (session_id, position, sha256, front_index_sha256)
             VALUES (?1, 4, 'aa', 'bb')",
            params![id],
        )
        .unwrap();
        assert_eq!(interrupted_readback(conn, f.volume_id, None).unwrap(), None);
        conn.execute(
            "UPDATE verification_sessions SET outcome = 'aborted' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        let r = interrupted_readback(conn, f.volume_id, None)
            .unwrap()
            .unwrap();
        assert_eq!(r.session_id, id);
        assert_eq!(r.checkpoints.front_index_sha256, "bb");
        assert_eq!(r.checkpoints.passed.get(&4).map(String::as_str), Some("aa"));
        // A quick one, even interrupted, read no content to continue from.
        conn.execute(
            "UPDATE verification_sessions SET verify_type = 'quick' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        assert_eq!(interrupted_readback(conn, f.volume_id, None).unwrap(), None);
    }

    /// ADR-0012's 2026-09-23 adoption rule wants a full readback wholly
    /// after a write abort, so a readback holding a file read back at or
    /// before the volume's recorded abort is not continued (issue #410) —
    /// else a verify started after the abort would carry reads from before
    /// it, and `volume resume` would adopt on them.
    #[test]
    fn a_readback_with_a_file_read_before_the_recorded_abort_is_not_continued() {
        let f = make_fixture();
        let conn = &f.conn;
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![f.volume_id],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO readback_checkpoints
                 (session_id, position, sha256, front_index_sha256, checked_at)
             VALUES (?1, 4, 'aa', 'bb', '2026-01-02 00:00:00')",
            params![id],
        )
        .unwrap();
        let abort_at = |at: &str| {
            conn.execute(
                "INSERT INTO events (timestamp, entity_type, entity_id, action)
                 VALUES (?1, 'volume', ?2, 'write_aborted')",
                params![at, f.volume_id],
            )
            .unwrap();
        };
        abort_at("2026-01-01 00:00:00");
        assert!(
            interrupted_readback(conn, f.volume_id, None)
                .unwrap()
                .is_some(),
            "positive control: every read postdates that abort"
        );
        abort_at("2026-01-02 00:00:00");
        assert_eq!(
            interrupted_readback(conn, f.volume_id, None).unwrap(),
            None,
            "a read in the abort's second is not after it"
        );
    }

    /// RV3-2 (#633): a readback holding a file read before a `cartridge
    /// erase` that reached the tape is not continued: what it read may be
    /// gone. An erase that wrote nothing (its contact closed with no chip
    /// re-read journalled: a dry run, a refusal), one before every read, and
    /// another volume's hold nothing back.
    #[test]
    fn a_readback_with_a_file_read_before_an_erase_began_is_not_continued() {
        let f = make_fixture();
        let conn = &f.conn;
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![f.volume_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO readback_checkpoints
                 (session_id, position, sha256, front_index_sha256, checked_at)
             VALUES (?1, 4, 'aa', 'bb', '2026-01-02 00:00:00')",
            params![conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO cartridges (id, barcode, media_type, nominal_capacity)
                 VALUES (90, 'BC-ERASE', 'LTO-6', 2500000000000),
                        (91, 'BC-OTHER', 'LTO-6', 2500000000000);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (90, ?1)",
            params![f.volume_id],
        )
        .unwrap();
        // (cartridge, by volume, opened, closed, reached the erase, continued)
        type Case<'a> = (Option<i64>, bool, &'a str, Option<&'a str>, bool, bool);
        let cases: [Case<'_>; 7] = [
            // Before every read.
            (
                Some(90),
                false,
                "2026-01-01 00:00:00",
                Some("2026-01-01 00:01:00"),
                true,
                true,
            ),
            // Wrote nothing.
            (
                Some(90),
                false,
                "2026-01-03 00:00:00",
                Some("2026-01-03 00:01:00"),
                false,
                true,
            ),
            // Another cartridge.
            (
                Some(91),
                false,
                "2026-01-03 00:00:00",
                Some("2026-01-03 00:01:00"),
                true,
                true,
            ),
            // Reached the tape.
            (
                Some(90),
                false,
                "2026-01-03 00:00:00",
                Some("2026-01-03 00:01:00"),
                true,
                false,
            ),
            // Its process died.
            (Some(90), false, "2026-01-03 00:00:00", None, false, false),
            // No serial read: found by its volume.
            (
                None,
                true,
                "2026-01-03 00:00:00",
                Some("2026-01-03 00:01:00"),
                true,
                false,
            ),
            // In the read's own second.
            (
                Some(90),
                false,
                "2026-01-01 23:59:00",
                Some("2026-01-02 00:00:00"),
                true,
                false,
            ),
        ];
        for (cartridge, by_volume, opened, closed, reached, continued) in cases {
            conn.execute(
                "INSERT INTO cartridge_contacts
                     (cartridge_id, volume_id, operation, device, opened_at, closed_at)
                 VALUES (?1, ?2, 'cartridge erase', '/dev/nst-test', ?3, ?4)",
                params![cartridge, by_volume.then_some(f.volume_id), opened, closed],
            )
            .unwrap();
            let contact = conn.last_insert_rowid();
            if reached {
                conn.execute(
                    "INSERT INTO mam_journal
                         (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
                     VALUES (?1, '/dev/sg-test', 'cartridge erase', 'cartridge_erase_recheck',
                             1, '[]', 'test')",
                    params![contact],
                )
                .unwrap();
            }
            assert_eq!(
                interrupted_readback(conn, f.volume_id, None)
                    .unwrap()
                    .is_some(),
                continued,
                "{cartridge:?} {opened} {closed:?} {reached}"
            );
            conn.execute("DELETE FROM mam_journal", []).unwrap();
            conn.execute("DELETE FROM cartridge_contacts", []).unwrap();
        }
    }

    /// ADR-0012 2026-10-07 item 1: a continuation whose oldest checkpoint
    /// is older than the volume's resolved `verify_interval_days` (the
    /// tightest among the archive sets of the units written to it) is not
    /// continued — everything is read again, so a readback never carries a
    /// read older than the policy allows any verify to be.
    #[test]
    fn a_readback_whose_oldest_read_is_older_than_the_verify_interval_is_not_continued() {
        let f = make_fixture();
        let conn = &f.conn;
        let u = &f.units[0];
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'interrupted')",
            params![u.stage_set_id, u.snapshot_id, f.volume_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![f.volume_id],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        let read_days_ago = |days: i64| {
            conn.execute("DELETE FROM readback_checkpoints", [])
                .unwrap();
            for (p, d) in [(4, days), (5, 0)] {
                conn.execute(
                    "INSERT INTO readback_checkpoints
                         (session_id, position, sha256, front_index_sha256, checked_at)
                     VALUES (?1, ?2, 'aa', 'bb', datetime('now', ?3))",
                    params![id, p, format!("-{d} days")],
                )
                .unwrap();
            }
        };

        // No archive set names an interval: no limit (the positive control).
        read_days_ago(400);
        assert!(
            interrupted_readback(conn, f.volume_id, None)
                .unwrap()
                .is_some(),
            "with no verify interval, any interrupted readback is continued"
        );

        conn.execute(
            "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('loose', 90)",
            [],
        )
        .unwrap();
        let loose = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('tight', 30)",
            [],
        )
        .unwrap();
        let tight = conn.last_insert_rowid();
        let set_of_unit = |set: i64| {
            conn.execute(
                "UPDATE units SET archive_set_id = ?1 WHERE name = 'unit-alpha'",
                params![set],
            )
            .unwrap();
        };
        set_of_unit(loose);
        read_days_ago(31);
        assert!(
            interrupted_readback(conn, f.volume_id, None)
                .unwrap()
                .is_some(),
            "31 days is inside a 90-day interval"
        );
        // A second unit on the same volume, in the tighter set: the
        // volume's interval is the tightest of its units'.
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, archive_set_id, status)
             SELECT 'unit-uuid-2', 'unit-beta', tenant_id, ?1, 'active'
               FROM units WHERE name = 'unit-alpha'",
            params![tight],
        )
        .unwrap();
        let beta = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/unit-beta', 1, 32)",
            params![beta],
        )
        .unwrap();
        let beta_snap = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![beta_snap],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'interrupted')",
            params![conn.last_insert_rowid(), beta_snap, f.volume_id],
        )
        .unwrap();
        assert_eq!(
            interrupted_readback(conn, f.volume_id, None).unwrap(),
            None,
            "the oldest read (31 days) is older than the volume's 30-day interval"
        );
        read_days_ago(29);
        assert!(
            interrupted_readback(conn, f.volume_id, None)
                .unwrap()
                .is_some(),
            "29 days is inside it"
        );
    }

    /// Issue #453: `[defaults] verify_interval_days` is the interval of every
    /// unit whose archive set names none (`policy::resolve`'s order), so it
    /// bounds a continued readback too. The same readback, 31 days old, is
    /// continued with no default, refused under a 30-day one, continued under
    /// a 90-day one; a unit in a set that names no interval takes the default
    /// like a unit in no set; and a set's own, looser interval still wins.
    #[test]
    fn the_defaults_interval_bounds_a_readback_for_units_whose_set_names_none() {
        let f = make_fixture();
        let conn = &f.conn;
        let u = &f.units[0];
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'interrupted')",
            params![u.stage_set_id, u.snapshot_id, f.volume_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![f.volume_id],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        for p in [4, 5] {
            conn.execute(
                "INSERT INTO readback_checkpoints
                     (session_id, position, sha256, front_index_sha256, checked_at)
                 VALUES (?1, ?2, 'aa', 'bb', datetime('now', '-31 days'))",
                params![id, p],
            )
            .unwrap();
        }
        let continued = |default: Option<i64>| {
            interrupted_readback(conn, f.volume_id, default)
                .unwrap()
                .is_some()
        };

        assert!(continued(None), "no default, no set: no limit");
        assert!(!continued(Some(30)), "31 days is past a 30-day default");
        assert!(continued(Some(90)), "31 days is inside a 90-day default");

        // A set that names no interval defers to the default, as `resolve` does.
        conn.execute(
            "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('silent', NULL)",
            [],
        )
        .unwrap();
        let set = conn.last_insert_rowid();
        conn.execute(
            "UPDATE units SET archive_set_id = ?1 WHERE name = 'unit-alpha'",
            params![set],
        )
        .unwrap();
        assert!(continued(None));
        assert!(!continued(Some(30)), "a set naming none takes the default");

        // A set's own interval wins over the default, looser or tighter.
        conn.execute(
            "UPDATE archive_sets SET verify_interval_days = 90 WHERE id = ?1",
            params![set],
        )
        .unwrap();
        assert!(
            continued(Some(30)),
            "the set's 90 days outranks the default"
        );
        conn.execute(
            "UPDATE archive_sets SET verify_interval_days = 7 WHERE id = ?1",
            params![set],
        )
        .unwrap();
        assert!(
            !continued(Some(365)),
            "the set's 7 days outranks the default"
        );
    }

    /// The column `archive_sets.verify_interval_days` has no bound:
    /// `archive-set create/edit` and `sync` refuse a new value below 1
    /// (#422), but a row written before that keeps whatever it holds, and
    /// nothing bounds it from above. The age gate is total over any stored
    /// value — a value of 0 or below means every read is already too old
    /// (as `audit` reads it: always overdue), and one too large for any
    /// date means no limit — rather than an error that blocks every full
    /// confirm and verify of the volume until the set is edited.
    #[test]
    fn the_readback_age_gate_is_total_over_any_verify_interval() {
        let f = make_fixture();
        let conn = &f.conn;
        let u = &f.units[0];
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'interrupted')",
            params![u.stage_set_id, u.snapshot_id, f.volume_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             VALUES (?1, 'full', 'aborted')",
            params![f.volume_id],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        for p in [4, 5] {
            conn.execute(
                "INSERT INTO readback_checkpoints
                     (session_id, position, sha256, front_index_sha256, checked_at)
                 VALUES (?1, ?2, 'aa', 'bb', datetime('now', '-1 days'))",
                params![id, p],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO archive_sets (name, verify_interval_days) VALUES ('odd', NULL)",
            [],
        )
        .unwrap();
        let set = conn.last_insert_rowid();
        conn.execute(
            "UPDATE units SET archive_set_id = ?1 WHERE name = 'unit-alpha'",
            params![set],
        )
        .unwrap();
        let with_interval = |days: i64| {
            conn.execute(
                "UPDATE archive_sets SET verify_interval_days = ?1 WHERE id = ?2",
                params![days, set],
            )
            .unwrap();
            interrupted_readback(conn, f.volume_id, None)
                .unwrap_or_else(|e| panic!("verify_interval_days = {days}: {e:#}"))
        };

        for days in [-1, 0] {
            assert_eq!(
                with_interval(days),
                None,
                "verify_interval_days = {days}: every read is already too old"
            );
        }
        for days in [5_000_000, i64::MAX] {
            assert!(
                with_interval(days).is_some(),
                "verify_interval_days = {days}: past any date, so no limit"
            );
        }
        // The positive control: an ordinary interval still decides.
        assert!(with_interval(2).is_some(), "1 day is inside 2");
    }

    /// Issue #397's other order: a resume whose seal is RECORDED but does
    /// not read back re-enters confirm seal FIRST, so the unreadable seal
    /// is found at one read rather than after a forward pass over the whole
    /// tape. (The seal-last pass is only for a seal this session has just
    /// written or just parsed.) With issue #403: a seal whose bytes this
    /// resume's contact check already read (they came back, but do not
    /// parse) is not read again at all; one whose read failed is read once
    /// more, first.
    #[test]
    fn a_resume_whose_recorded_seal_does_not_read_confirms_seal_first() {
        for eio in [false, true] {
            let f = make_fixture();
            let volume_id = f.volume_id;
            let keys = f.keys.clone();
            let (conn, _pending, _store, fake, seal, _dirs) = sealed_on_a_fake_tape_keeping_dirs(f);
            conn.execute(
                "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                params![volume_id],
            )
            .unwrap();
            // What `write::finish_session` records once `seal()` returns.
            conn.execute(
                "UPDATE volumes SET sealed_at = datetime('now') WHERE id = ?1",
                params![volume_id],
            )
            .unwrap();
            {
                let mut st = fake.state();
                if eio {
                    // The seal marker fails to read (EIO before a byte).
                    st.unreadable.push(seal);
                } else {
                    // The seal marker no longer parses (one block of garbage).
                    let block = st.block_size;
                    st.files[seal as usize] = vec![0xA5; block];
                }
            }
            let mut store = TapeStore::from_ops(fake.boxed(), u64::MAX).unwrap();
            let pending = match InterruptedSession::rehydrate(&conn, volume_id)
                .unwrap()
                .expect("resumable")
                .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            {
                ResumeOutcome::Confirming(p) => p,
                _ => panic!("a recorded seal re-enters confirm (eio: {eio})"),
            };
            fake.clear_ops();
            let outcome = pending.confirm(&conn, &mut store, Tier::Integrity).unwrap();
            assert!(
                matches!(outcome, ConfirmOutcome::Inconclusive(_)),
                "an unreadable seal is inconclusive, not quarantine (eio: {eio})"
            );
            let reads: Vec<u32> = fake
                .ops()
                .into_iter()
                .filter_map(|op| match op {
                    Op::Read(p) | Op::ReadHead(p) => Some(p),
                    _ => None,
                })
                .collect();
            if eio {
                assert_eq!(reads, vec![seal], "the seal, and nothing after it");
            } else {
                assert_eq!(
                    reads,
                    Vec::<u32>::new(),
                    "the seal the contact read is not read again, and nothing after it"
                );
            }
        }
    }

    /// Issue #408: a drive error partway through a file that is NOT a full
    /// medium — an EIO, a bus reset — leaves the session `interrupted`, not
    /// aborted: the files before it are whole, exactly the state a crash
    /// leaves and resume already repositions from. The slice goes back to
    /// `pending`, and `resume` writes it again and the session seals. It
    /// used to be a terminal abort.
    #[test]
    fn a_drive_error_mid_file_interrupts_and_resume_completes() {
        let f = make_fixture();
        let mut store = Recording::new();
        let slice = f.units[0].slices[0].clone();
        let position = slice_position(&f, slice.slice_id);
        store.fail_on = Some((position, 10));
        store.fail_eio = true;
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let interrupted = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Interrupted(i) => i,
            ExecuteOutcome::Aborted(a) => panic!("a drive error must not abort: {}", a.reason),
            ExecuteOutcome::Ready(_) => panic!("expected Interrupted"),
        };
        let reason = interrupted.reason().unwrap().to_string();
        assert!(
            reason.contains("tape I/O error") && reason.contains(&format!("position {position}")),
            "{reason}"
        );
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["interrupted"]);
        let wp: String = f
            .conn
            .query_row(
                "SELECT status FROM write_positions WHERE stage_slice_id = ?1",
                params![slice.slice_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wp, "pending");

        store.fail_on = None;
        let ready = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Ready(r) => r,
            _ => panic!("expected the resume to finish the write"),
        };
        match ready
            .seal(&mut store)
            .unwrap()
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(_) => {}
            _ => panic!("expected Sealed"),
        }
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["completed"]);
    }

    /// Issue #408: a STAGED file that cannot be read mid-write (here: the
    /// path now names a directory, so every read fails with EISDIR — a
    /// stand-in for an EIO from a failing staging disk) leaves the session
    /// `interrupted`, the error named as the source's, not the tape's. Once
    /// the file is back, `resume` completes the write. It used to abort the
    /// session for good and blame the tape.
    #[test]
    fn a_staged_file_read_error_interrupts_and_resume_completes() {
        let f = make_fixture();
        let mut store = MemStore::new(BS as usize);
        let planned = f
            .built
            .into_validated(&f.keys, SliceCheck::Size, &mut store)
            .unwrap()
            .plan(&f.conn, f.volume_id, &f.units)
            .unwrap();
        let path = f.units[0].slices[1].staging_path.clone();
        let good = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        let interrupted = match planned.execute(&f.conn, &mut store).unwrap() {
            ExecuteOutcome::Interrupted(i) => i,
            ExecuteOutcome::Aborted(a) => {
                panic!("a staged-file read error must not abort: {}", a.reason)
            }
            ExecuteOutcome::Ready(_) => panic!("expected Interrupted"),
        };
        let reason = interrupted.reason().unwrap().to_string();
        assert!(reason.contains("staged source read error"), "{reason}");
        assert!(!reason.contains("tape I/O error"), "{reason}");
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["interrupted"]);

        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, &good).unwrap();
        // What `volume resume` does in a new process: the session comes
        // back from the catalog and the session directory, not from memory.
        drop(interrupted);
        let interrupted = InterruptedSession::rehydrate(&f.conn, f.volume_id)
            .unwrap()
            .expect("the interrupted session is resumable");
        let ready = match interrupted
            .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
            .unwrap()
        {
            ResumeOutcome::Ready(r) => r,
            _ => panic!("expected the resume to finish the write"),
        };
        match ready
            .seal(&mut store)
            .unwrap()
            .confirm(&f.conn, &mut store, Tier::Integrity)
            .unwrap()
        {
            ConfirmOutcome::Sealed(_) => {}
            _ => panic!("expected Sealed"),
        }
        assert_eq!(statuses_on(&f.conn, f.volume_id), vec!["completed"]);
    }

    /// ADR-0012 2026-10-06 item 24 (#392): `writes.write_verified` means
    /// "this write was fully read back". A passing Integrity confirm sets
    /// it on the rows it completes; a passing quick (Navigable) confirm,
    /// which reads File 0, the front index and the seal only, leaves it 0.
    #[test]
    fn a_full_confirm_marks_the_write_verified_and_a_quick_one_does_not() {
        for (tier, want) in [(Tier::Integrity, true), (Tier::Navigable, false)] {
            let f = make_fixture();
            let mut store = MemStore::new(BS as usize);
            let planned = f
                .built
                .into_validated(&f.keys, SliceCheck::Size, &mut store)
                .unwrap()
                .plan(&f.conn, f.volume_id, &f.units)
                .unwrap();
            let ExecuteOutcome::Ready(ready) = planned.execute(&f.conn, &mut store).unwrap() else {
                panic!("expected Ready");
            };
            let outcome = ready
                .seal(&mut store)
                .unwrap()
                .confirm(&f.conn, &mut store, tier)
                .unwrap();
            assert!(matches!(outcome, ConfirmOutcome::Sealed(_)), "{tier:?}");
            let rows: Vec<(String, bool)> = f
                .conn
                .prepare("SELECT status, write_verified FROM writes WHERE volume_id = ?1")
                .unwrap()
                .query_map(params![f.volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(rows, vec![("completed".to_string(), want)], "{tier:?}");
        }
    }

    // ── #420: the short ending (volume-format-v3.md §5-§5.2, §6;
    // layout-session.md "The short ending") ──
    mod short_ending {
        use super::*;
        use crate::store::{LbpRefusalAt, Mismatch, MismatchKind, Protection};

        /// These tests' block size: small, so a slice is several blocks and
        /// File 1 more than one. The doubles model st past the early warning
        /// (`store::MediumEnd`): the block that reaches the warning is
        /// accepted and arms a refusal of the NEXT block write, and a filemark
        /// disarms it — so a warning shows only in an entry with a block
        /// after the one that reached it.
        const SBS: u64 = 4096;
        /// The drive's `post_warning_bytes` these sessions are told.
        const POST_WARNING: u64 = 99_008_000_000;

        /// A session's world: the catalog, the built Layout and what `plan`
        /// needs, with every unit's name and stage-set id in plan order.
        struct Short {
            conn: Connection,
            built: BuiltLayout,
            keys: KeyAvailability,
            units: Vec<BuildUnit>,
            volume_id: i64,
            _dirs: (TempDir, TempDir),
        }

        /// One tenant, `units` in plan order (name, each slice's length in
        /// bytes), every slice's bytes distinct block by block (so a block
        /// written twice changes the file's hash), staged on disk.
        fn short_fixture(units: &[(&'static str, &[usize])]) -> Short {
            span_fixture(units, &[])
        }

        /// [`short_fixture`], with the units named in `spannable` planned as
        /// writes that may span (#478, ADR-0012 item 121): each one's span
        /// lists every slice of its stage set, and this tape plans them all.
        fn span_fixture(units: &[(&'static str, &[usize])], spannable: &[&str]) -> Short {
            let conn = db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('operator', 1, 'active')",
                [],
            )
            .unwrap();
            let operator_id = conn.last_insert_rowid();
            let op_key = crate::crypto::keys::generate_keypair();
            conn.execute(
                "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
                 VALUES (?1, 'operator-key', ?2, ?3, 'primary', 1)",
                params![operator_id, op_key.fingerprint, op_key.public_key],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('alpha', 0, 'active')",
                [],
            )
            .unwrap();
            let tenant_id = conn.last_insert_rowid();
            let tenant_key = crate::crypto::keys::generate_keypair();
            conn.execute(
                "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type, is_active)
                 VALUES (?1, 'alpha-key', ?2, ?3, 'primary', 1)",
                params![tenant_id, tenant_key.fingerprint, tenant_key.public_key],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('SHORT01', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
                [],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();

            let slices_dir = tempfile::tempdir().unwrap();
            let mut build_units = Vec::new();
            for (u, (name, lengths)) in units.iter().enumerate() {
                conn.execute(
                    "INSERT INTO units (uuid, name, tenant_id, current_path, status)
                     VALUES (?1, ?2, ?3, ?4, 'active')",
                    params![
                        format!("uuid-{name}"),
                        name,
                        tenant_id,
                        format!("/tmp/{name}")
                    ],
                )
                .unwrap();
                let unit_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                     VALUES (?1, 1, 'staged', ?2, 1, 32)",
                    params![unit_id, format!("/tmp/{name}")],
                )
                .unwrap();
                let snapshot_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                    params![snapshot_id],
                )
                .unwrap();
                let stage_set_id = conn.last_insert_rowid();
                let slices = lengths
                    .iter()
                    .enumerate()
                    .map(|(n, len)| {
                        let content: Vec<u8> = (0..*len)
                            .map(|o| (o / SBS as usize + 31 * u + 7 * n) as u8)
                            .collect();
                        fake_slice(
                            &conn,
                            slices_dir.path(),
                            stage_set_id,
                            n as i64 + 1,
                            &content,
                        )
                    })
                    .collect::<Vec<BuildSlice>>();
                let span = spannable.contains(name).then(|| build::UnitSpan {
                    slices: slices.iter().map(build::SpanSlice::from).collect(),
                });
                build_units.push(BuildUnit {
                    stage_set_id,
                    snapshot_id,
                    unit_name: name.to_string(),
                    unit_uuid: format!("uuid-{name}"),
                    tenant_id,
                    tar_version: None,
                    recorded: Default::default(),
                    stream_bytes: 0,
                    compression: None,
                    snapshot_version: 1,
                    slices,
                    span,
                });
            }

            let (built, keys, session_dir) = build_tape(
                &conn,
                "SHORT01",
                "6f9619ff-8b86-d011-b42d-00cf4fc964ff",
                &build_units,
            );
            Short {
                conn,
                built,
                keys,
                units: build_units,
                volume_id,
                _dirs: (slices_dir, session_dir),
            }
        }

        /// Build `units` onto the volume `label` of `conn`'s catalog, for
        /// the tenant `alpha` and the operator, with their keys read from the
        /// catalog: the Layout, the keys `validate` wants, and the session
        /// directory it is frozen in.
        fn build_tape(
            conn: &Connection,
            label: &str,
            volume_uuid: &str,
            units: &[BuildUnit],
        ) -> (BuiltLayout, KeyAvailability, TempDir) {
            let key_of = |operator: bool| -> (i64, String) {
                conn.query_row(
                    "SELECT t.id, k.public_key FROM tenants t
                     JOIN encryption_keys k ON k.tenant_id = t.id
                     WHERE t.is_operator = ?1",
                    params![operator],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
            };
            let (_, operator_key) = key_of(true);
            let (tenant_id, tenant_key) = key_of(false);
            let inputs = BuildInputs {
                tables: None,
                label: label.to_string(),
                volume_uuid: volume_uuid.to_string(),
                media_type: "LTO-6".to_string(),
                tapectl_version: "0.1.0-test".to_string(),
                created_at: "2026-10-20T00:00:00Z".to_string(),
                block_size: SBS,
                usable_bytes: 1_000_000 * SBS,
                enospc_buffer: SBS,
                nominal_capacity: 2_500_000_000_000,
                mam_capacity: 0,
                mam_manufacturer: String::new(),
                mam_serial: String::new(),
                cartridge_identity_source: None,
                mam_length: 0,
                mam_loads: 0,
                units: units.to_vec(),
                tenants: vec![TenantInfo {
                    tenant_id,
                    tenant_name: "alpha".to_string(),
                    public_keys: vec![tenant_key],
                }],
                operator_public_keys: vec![operator_key],
                escrow_public_key: None,
                catalog_db_path: None,
                index: None,
            };
            let session_dir = tempfile::tempdir().unwrap();
            let built = build::build(&inputs, session_dir.path()).unwrap();
            let keys = KeyAvailability {
                tenant_ids: vec![tenant_id],
                tenants_with_active_key: [tenant_id].into_iter().collect(),
                operator_key_present: true,
                escrow_recipient_present: None,
                stage_sets_lacking_escrow: None,
            };
            (built, keys, session_dir)
        }

        /// The next tape of a span (#478): a new volume `label` in `s`'s
        /// catalog, `units` planned on it, staged from the slices `s` staged.
        /// Hands back `s`'s session directory too, for a test whose first
        /// session is not over yet.
        fn next_tape(s: Short, label: &str, units: Vec<BuildUnit>) -> (Short, TempDir) {
            let Short {
                conn,
                _dirs: (slices_dir, first_session),
                ..
            } = s;
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
                params![label],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();
            let (built, keys, session_dir) =
                build_tape(&conn, label, "7a0b1c2d-3e4f-4a5b-8c6d-7e8f9a0b1c2d", &units);
            (
                Short {
                    conn,
                    built,
                    keys,
                    units,
                    volume_id,
                    _dirs: (slices_dir, session_dir),
                },
                first_session,
            )
        }

        /// Three blocks less a little: a slice the warning can come in.
        const SLICE: usize = 3 * SBS as usize - 100;

        /// The plan most tests use: `a` (two slices), `b` (two), `c` (one).
        fn three_units() -> Short {
            short_fixture(&[
                ("a", &[SLICE, SLICE]),
                ("b", &[SLICE, SLICE]),
                ("c", &[SLICE]),
            ])
        }

        /// The Layout position of unit `unit`'s slice `n` (0-based).
        fn slice_at(s: &Short, unit: usize, n: usize) -> u32 {
            let id = s.units[unit].slices[n].slice_id;
            s.built
                .layout
                .entries
                .iter()
                .find(|e| matches!(e.kind, ZoneKind::Slice { stage_slice_id } if stage_slice_id == id))
                .unwrap()
                .position as u32
        }

        /// The on-tape bytes before Layout position `position`.
        fn bytes_before(s: &Short, position: u32) -> u64 {
            s.built
                .layout
                .entries
                .iter()
                .filter(|e| (e.position as u32) < position)
                .map(|e| e.on_tape_bytes(SBS).unwrap())
                .sum()
        }

        /// A MemStore whose early warning comes one byte into Layout
        /// position `position`: that entry's first block reaches it, and its
        /// second is the first refused.
        fn warning_in(s: &Short, position: u32) -> MemStore {
            MemStore::new(SBS as usize).with_early_warning_after(bytes_before(s, position) + 1)
        }

        fn planned_seal(s: &Short) -> u32 {
            planned_seal_position(&s.built.layout).unwrap()
        }

        /// Validate, plan (telling the session the drive's
        /// `post_warning_bytes`) and execute `s` against `store`.
        fn execute(s: Short, store: &mut MemStore) -> (Short, ExecuteOutcome) {
            let Short {
                conn,
                built,
                keys,
                units,
                volume_id,
                _dirs,
            } = s;
            let layout = built.layout.clone();
            let session_dir = built.session_dir.clone();
            let outcome = built
                .into_validated(&keys, SliceCheck::Size, store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap()
                .with_post_warning_bytes(Some(POST_WARNING))
                .execute(&conn, store)
                .unwrap();
            (
                Short {
                    conn,
                    built: BuiltLayout {
                        layout,
                        session_dir,
                    },
                    keys,
                    units,
                    volume_id,
                    _dirs,
                },
                outcome,
            )
        }

        fn ready(outcome: ExecuteOutcome) -> ReadyToSeal {
            match outcome {
                ExecuteOutcome::Ready(r) => r,
                ExecuteOutcome::Aborted(a) => panic!("expected Ready, got Aborted: {}", a.reason),
                ExecuteOutcome::Interrupted(_) => panic!("expected Ready, got Interrupted"),
            }
        }

        fn sealed(outcome: ConfirmOutcome) -> SealedSession {
            match outcome {
                ConfirmOutcome::Sealed(s) => s,
                ConfirmOutcome::Quarantined(q) => panic!("expected Sealed, got {:?}", q.reason),
                ConfirmOutcome::Inconclusive(i) => {
                    panic!(
                        "expected Sealed, got Inconclusive: {:?}",
                        i.evidence.mismatches
                    )
                }
            }
        }

        /// Each unit's write status and snapshot status, in plan order.
        fn rows(s: &Short) -> Vec<(String, String, String)> {
            s.conn
                .prepare(
                    "SELECT u.name, w.status, sn.status FROM writes w
                     JOIN snapshots sn ON sn.id = w.snapshot_id
                     JOIN units u ON u.id = sn.unit_id
                     WHERE w.volume_id = ?1 ORDER BY w.id",
                )
                .unwrap()
                .query_map(params![s.volume_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        fn row(name: &str, write: &str, snapshot: &str) -> (String, String, String) {
            (name.to_string(), write.to_string(), snapshot.to_string())
        }

        /// `volumes.status`, `.ended_after`, `.observed_condition`.
        fn volume(s: &Short) -> (String, Option<i64>, String) {
            s.conn
                .query_row(
                    "SELECT status, ended_after, observed_condition FROM volumes WHERE id = ?1",
                    params![s.volume_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        }

        /// Every `write_early_warning` event: (field, old, new, details).
        fn warning_events(s: &Short) -> Vec<(String, Option<String>, String, String)> {
            s.conn
                .prepare(
                    "SELECT field, old_value, new_value, details FROM events
                     WHERE entity_type = 'volume' AND entity_id = ?1
                       AND action = 'write_early_warning' ORDER BY id",
                )
                .unwrap()
                .query_map(params![s.volume_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        /// The `write_positions` statuses of unit `unit`, by Layout position.
        fn positions(s: &Short, unit: usize) -> Vec<(i64, String)> {
            s.conn
                .prepare(
                    "SELECT CAST(wp.position AS INTEGER), wp.status FROM write_positions wp
                     JOIN writes w ON w.id = wp.write_id
                     WHERE w.stage_set_id = ?1 ORDER BY 1",
                )
                .unwrap()
                .query_map(params![s.units[unit].stage_set_id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        /// File 0 as every tape 2.2.0 writes states it, which needs no
        /// feature for a short seal (D1, `volume-format-v3.md` §1.2):
        /// `requires = ["mlkem768x25519"]` (item 336). A no-op that checks
        /// it; it was 1.6.0's rewrite to `["short-seal"]`.
        fn requiring_short_seal(file0: &[u8]) -> Vec<u8> {
            let text = String::from_utf8_lossy(format::without_nul_padding(file0)).to_string();
            assert!(
                text.contains("\nrequires = [\"mlkem768x25519\"]\n"),
                "{text}"
            );
            file0.to_vec()
        }

        fn parsed_seal(bytes: &[u8]) -> format::ParsedSeal {
            format::parse_seal_marker(&String::from_utf8_lossy(bytes)).unwrap()
        }

        /// The warning in a unit's FIRST slice: that unit is cut, and so is
        /// every unit planned after it; the units wholly before it complete.
        /// The rows, the snapshots, `ended_after`, the event, the seal's
        /// bytes and the operator's text, through a passing quick confirm.
        #[test]
        fn the_early_warning_in_a_units_first_slice_seals_short_and_cuts_it_and_every_unit_after() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let m = planned_seal(&s);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });

            // W4: no data entry after K; W5: the event, before the seal.
            assert_eq!(
                store.files.len() as u32,
                k + 1,
                "files 0 to K, nothing after"
            );
            let events = warning_events(&s);
            assert_eq!(events.len(), 1, "{events:?}");
            let (field, old, new, details) = &events[0];
            assert_eq!(field, "ended_after");
            assert_eq!(*old, None);
            assert_eq!(new, &k.to_string());
            let details: serde_json::Value = serde_json::from_str(details).unwrap();
            // From BOT to the first refused block: K's first block went in.
            assert_eq!(
                details["bytes_at"].as_u64(),
                Some(bytes_before(&s, k) + SBS),
                "{details}"
            );
            // K is three blocks: its second and third were each refused once.
            assert_eq!(details["refusals"].as_u64(), Some(2), "{details}");
            assert_eq!(details["post_warning_bytes"].as_u64(), Some(POST_WARNING));
            assert_eq!(details["seal"].as_str(), Some("short"));
            assert!(
                events[0].3.starts_with("{\"bytes_at\": ",)
                    && events[0].3.contains(", \"refusals\": ")
                    && events[0].3.contains(", \"post_warning_bytes\": ")
                    && events[0].3.ends_with(", \"seal\": \"short\"}"),
                "the spec's key order: {}",
                events[0].3
            );

            // The short seal at K+1, with a synchronous filemark.
            let pending = ready.seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert!(pending.readback_past_warning());
            assert_eq!(store.files.len() as u32, k + 2);
            assert_eq!(store.syncs.last(), Some(&true));
            let seal = parsed_seal(&store.files[k as usize + 1]);
            assert_eq!(seal.ended_after, Some(u64::from(k)));
            assert_eq!(seal.file_count as u32, k + 2);
            assert_eq!(
                seal.requires,
                ["mlkem768x25519"],
                "item 336: a 2.2.0 seal states the post-quantum fence"
            );
            assert_eq!(
                seal.ending(u64::from(m) + 1),
                format::SealEnding::Short {
                    ended_after: u64::from(k)
                }
            );
            let fi = s
                .built
                .layout
                .entries
                .iter()
                .find(|e| matches!(e.kind, ZoneKind::FrontIndex))
                .unwrap();
            assert_eq!(
                Some(&seal.front_index_sha256),
                fi.sha256.as_ref(),
                "binds File 3"
            );

            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Short { ended_after: k });
            assert_eq!(done.unwritten_units, ["c"]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "range", "staged")
                ]
            );
            assert_eq!(
                volume(&s),
                ("sealed".into(), Some(i64::from(k)), "ok".into())
            );
            // The range's slice that reached the tape stays recorded; the
            // one that did not stays pending. A unit planned and not written
            // has no row and no positions.
            assert_eq!(
                positions(&s, 1),
                [
                    (i64::from(k), "written".to_string()),
                    (i64::from(k) + 1, "pending".to_string())
                ]
            );
            assert_eq!(positions(&s, 2), []);

            let report = done.short_ending_report().unwrap();
            assert!(report.contains("sealed short"), "{report}");
            assert!(report.contains(&format!("tape file {k}")), "{report}");
            assert!(
                report.contains("Planned and not written (still staged): c."),
                "{report}"
            );
            assert!(
                report.contains("`tapectl volume write <label>`"),
                "{report}"
            );
        }

        /// The warning in a unit's LAST slice: that unit is whole on the
        /// tape and completes; only the units after it are cut.
        #[test]
        fn the_early_warning_in_a_units_last_slice_completes_that_unit() {
            let s = three_units();
            let k = slice_at(&s, 1, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            let done = sealed(
                ready
                    .seal(&mut store)
                    .unwrap()
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.unwritten_units, ["c"]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "completed", "current")
                ]
            );
            assert_eq!(volume(&s).1, Some(i64::from(k)));
        }

        /// The warning in the last data slice (K = M-1): the full seal at M,
        /// as planned, recorded as such in the event; every unit completes
        /// and `ended_after` stays NULL. The readback past the warning is
        /// owed (`readback_past_warning`).
        #[test]
        fn the_early_warning_in_the_last_data_slice_seals_full() {
            let s = three_units();
            let k = slice_at(&s, 2, 0);
            let m = planned_seal(&s);
            assert_eq!(k + 1, m, "c's slice is the last data slice");
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert_eq!(ready.ending(), Ending::Full);
            let events = warning_events(&s);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].2, k.to_string(), "new_value is K = M-1");
            assert!(
                events[0].3.ends_with("\"seal\": \"full\"}"),
                "{}",
                events[0].3
            );

            let pending = ready.seal(&mut store).unwrap();
            assert!(pending.readback_past_warning());
            let seal = parsed_seal(&store.files[m as usize]);
            assert_eq!(seal.ended_after, Some(u64::from(m - 1)));
            assert_eq!(seal.ending(u64::from(m) + 1), format::SealEnding::Full);
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Full);
            assert!(done.unwritten_units.is_empty());
            assert_eq!(done.short_ending_report(), None);
            assert!(rows(&s)
                .iter()
                .all(|(_, w, sn)| w == "completed" && sn == "current"));
            assert_eq!(volume(&s), ("sealed".into(), None, "ok".into()));
        }

        /// A warning before the first data slice (here in File 1, the system
        /// guide) aborts (W6): no event, no seal, the tape unsealed, every
        /// row `aborted`, the reason naming the warning.
        #[test]
        fn the_early_warning_before_the_first_data_slice_aborts_unsealed() {
            let s = three_units();
            let file1 = &s.built.layout.entries[1];
            assert!(
                file1.size_bytes.unwrap() > SBS,
                "File 1 spans blocks at this block size, so the warning can show in it"
            );
            let mut store = warning_in(&s, 1);
            let (s, outcome) = execute(s, &mut store);
            let ExecuteOutcome::Aborted(aborted) = outcome else {
                panic!("a warning before the data zone aborts");
            };
            assert!(
                aborted.reason.contains("early warning"),
                "{}",
                aborted.reason
            );
            assert!(aborted.reason.contains("tape file 1"), "{}", aborted.reason);
            assert!(aborted.reason.contains("W6"), "{}", aborted.reason);
            assert_eq!(
                store.files.len(),
                2,
                "File 1 written whole; nothing after it"
            );
            assert!(warning_events(&s).is_empty(), "no event for an abort");
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
            assert_eq!(volume(&s), ("initialized".into(), None, "ok".into()));
        }

        /// The hard end inside a slice past the warning (more than 16
        /// refusals of one block in a row) aborts as before 1.6.0: no event,
        /// no seal, the slice not recorded, every row `aborted`.
        #[test]
        fn the_hard_end_inside_a_slice_past_the_warning_aborts_unsealed() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k).with_enospc_after(bytes_before(&s, k) + 2 * SBS - 1);
            let (s, outcome) = execute(s, &mut store);
            let ExecuteOutcome::Aborted(aborted) = outcome else {
                panic!("the hard end aborts");
            };
            assert!(
                aborted.reason.contains(&format!("position {k}")),
                "{}",
                aborted.reason
            );
            assert_eq!(store.files.len() as u32, k, "slice K never recorded");
            assert!(store.early_warning().is_some(), "the warning came first");
            assert!(warning_events(&s).is_empty());
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
            assert_eq!(
                positions(&s, 1)[0],
                (i64::from(k), "failed".to_string()),
                "the slice the hard end stopped"
            );
        }

        /// A filemark the drive refuses is never retried (W3) and aborts
        /// (W6), even past the warning.
        #[test]
        fn a_refused_filemark_aborts_unsealed() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store =
                warning_in(&s, k).with_filemarks_refused_from(bytes_before(&s, k) + SBS);
            let (s, outcome) = execute(s, &mut store);
            assert!(matches!(outcome, ExecuteOutcome::Aborted(_)));
            assert!(warning_events(&s).is_empty());
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
        }

        /// Review 16 WP-14: the test above refuses the filemark with ENOSPC,
        /// which st gives a filemark ioctl only from its own flush of a held
        /// block. A WRITE FILEMARKS the DRIVE refuses comes back as EIO. That
        /// one is never retried either (W3), and it is a drive error, not a
        /// full medium: the session is left `interrupted` (#408), the entry
        /// not recorded, nothing sealed. (`volume-format-v3.md` W6 says a
        /// refused filemark aborts; with the kernel's errno it interrupts.
        /// This test states what the code does, it does not rule on W6.)
        #[test]
        fn a_filemark_the_drive_refuses_with_eio_is_never_retried_and_interrupts() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k)
                .with_filemarks_refused_from(bytes_before(&s, k) + SBS)
                .with_filemarks_refused_with_eio();
            let (s, outcome) = execute(s, &mut store);
            assert!(
                matches!(outcome, ExecuteOutcome::Interrupted(_)),
                "a drive error at a filemark interrupts"
            );
            assert!(
                rows(&s)
                    .iter()
                    .all(|(_, w, _)| w != "aborted" && w != "completed"),
                "{:?}",
                rows(&s)
            );
            assert_eq!(
                store.files.len() as u32,
                k,
                "the entry whose filemark was refused is not recorded, and nothing after it"
            );
            assert!(warning_events(&s).is_empty());
            assert_eq!(volume(&s).0, "initialized", "nothing sealed");
        }

        /// THE hazard item 114 exists for: a block st reported refused was in
        /// fact written, so slice K holds one block twice. A full confirm
        /// hashes K against File 3 and finds it: `ContentHashMismatch`,
        /// which proves the medium bad, so the volume is QUARANTINED (§5,
        /// `layout-session.md` "Transitions": a mismatch that proves the
        /// medium bad quarantines and aborts the session). Not sealed, not
        /// completed, and no row `cut` — `cut` is written only by a passing
        /// confirm. The positions after K are not read (§5 step 4).
        #[test]
        fn a_refused_block_that_was_written_is_caught_by_a_full_confirm_and_quarantines() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k).with_refused_blocks_written();
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert!(
                store.files[k as usize].len() as u64 > 3 * SBS,
                "the positive control: K holds a block twice"
            );
            let outcome = ready
                .seal(&mut store)
                .unwrap()
                .confirm(&s.conn, &mut store, Tier::Integrity)
                .unwrap();
            let ConfirmOutcome::Quarantined(q) = outcome else {
                panic!("the doubled block must be caught");
            };
            let QuarantineReason::ConfirmFailed(evidence) = q.reason else {
                panic!("a confirm finding");
            };
            assert!(evidence.mismatches.iter().any(|m| matches!(
                m,
                Mismatch {
                    position,
                    kind: MismatchKind::ContentHashMismatch,
                    ..
                } if *position == k
            )));
            assert!(rows(&s)
                .iter()
                .all(|(_, w, sn)| w == "aborted" && sn == "staged"));
            assert_eq!(
                volume(&s),
                ("initialized".into(), None, "quarantined".into()),
                "not sealed, ended_after not recorded"
            );
        }

        /// The same hazard under the DEFAULT quick confirm: item 114 reads
        /// entry K back under every tier, so it quarantines here too.
        #[test]
        fn a_refused_block_that_was_written_is_caught_by_the_quick_confirm_readback() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k).with_refused_blocks_written();
            let (s, outcome) = execute(s, &mut store);
            let outcome = ready(outcome)
                .seal(&mut store)
                .unwrap()
                .confirm(&s.conn, &mut store, Tier::Navigable)
                .unwrap();
            assert!(matches!(outcome, ConfirmOutcome::Quarantined(_)));
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
        }

        /// K = M-1 with the hazard: the seal is full, and the quick confirm
        /// still reads the last slice back (item 114: "whether the tape then
        /// sealed short or … full").
        #[test]
        fn the_quick_confirm_after_a_warning_in_the_last_slice_reads_that_slice_back() {
            let s = three_units();
            let k = slice_at(&s, 2, 0);
            let mut store = warning_in(&s, k).with_refused_blocks_written();
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert_eq!(ready.ending(), Ending::Full);
            let outcome = ready
                .seal(&mut store)
                .unwrap()
                .confirm(&s.conn, &mut store, Tier::Navigable)
                .unwrap();
            assert!(matches!(outcome, ConfirmOutcome::Quarantined(_)));
        }

        /// A full confirm of a short tape hashes files 0 to K and reads
        /// nothing after K (§5 step 4), and passes.
        #[test]
        fn a_full_confirm_of_a_short_tape_hashes_through_ended_after_and_passes() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let done = sealed(
                ready(outcome)
                    .seal(&mut store)
                    .unwrap()
                    .confirm(&s.conn, &mut store, Tier::Integrity)
                    .unwrap(),
            );
            assert_eq!(done.unwritten_units, ["c"]);
        }

        /// What `volume resume` finds after a crash between the event and
        /// the seal: the rows swept to `interrupted` (the startup sweep), the
        /// session rehydrated from the catalog.
        fn crashed_after_the_warning(s: &Short) -> InterruptedSession {
            s.conn
                .execute(
                    "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                    params![s.volume_id],
                )
                .unwrap();
            InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .expect("the swept session rehydrates")
        }

        /// A store that refuses every write and reposition but the ones a
        /// resume past the warning makes: `reposition_at_most` and the seal.
        /// Writing any data entry panics.
        struct NoDataWrites {
            inner: MemStore,
            planned_seal: u32,
        }

        impl Store for NoDataWrites {
            crate::delegate_store!(inner: capacity, read_file, reposition_for_resume, blank_at_bot, eod_at_or_before, files_on_medium, early_warning);
            fn execute(
                &mut self,
                src: &mut dyn std::io::Read,
                len: u64,
                sync: bool,
            ) -> Result<u64> {
                assert!(sync, "a resume past the warning writes only the seal");
                self.inner.execute(src, len, sync)
            }
            fn reposition_at_most(&mut self, file_index: u32) -> Result<u32> {
                assert!(file_index < self.planned_seal);
                self.inner.reposition_at_most(file_index)
            }
        }

        /// Run `interrupted`'s resume over `store`, expecting it ready to
        /// seal.
        fn resume_to_ready(
            s: &Short,
            interrupted: InterruptedSession,
            store: &mut dyn Store,
        ) -> ReadyToSeal {
            match interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, store, || false)
                .unwrap()
            {
                ResumeOutcome::Ready(r) => r,
                ResumeOutcome::Aborted(a) => panic!("expected Ready, got Aborted: {}", a.reason),
                ResumeOutcome::Confirming(_) => panic!("expected Ready, got Confirming"),
                ResumeOutcome::Quarantined(q) => panic!("expected Ready, got {:?}", q.reason),
                ResumeOutcome::Interrupted(_) => panic!("expected Ready, got Interrupted"),
            }
        }

        /// A crash after the warning's event, before the seal: resume reads
        /// the event, writes no slice, and seals short at K+1 (step 3); the
        /// confirm splits the rows as if nothing had happened. No second
        /// event.
        #[test]
        fn a_crash_after_the_warning_resumes_to_the_short_seal_without_writing_a_slice() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            drop(ready(outcome)); // the crash: no seal
            let interrupted = crashed_after_the_warning(&s);
            let mut store = NoDataWrites {
                inner: store,
                planned_seal: planned_seal(&s),
            };
            let ready = resume_to_ready(&s, interrupted, &mut store);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            let pending = ready.seal(&mut store).unwrap();
            assert_eq!(store.inner.files.len() as u32, k + 2);
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.unwritten_units, ["c"]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "range", "staged")
                ]
            );
            assert_eq!(volume(&s).1, Some(i64::from(k)));
            assert_eq!(warning_events(&s).len(), 1, "no second event");
        }

        /// The medium lost files the catalog recorded written (#403): the
        /// tape holds only up to `a`'s last slice. Resume seals at
        /// P = min(K+1, N) = N with `ended_after = P-1`, and the positions
        /// from P go back to `pending`; `a` is whole, `b` and `c` cut.
        #[test]
        fn a_resume_after_the_warning_seals_after_the_last_file_the_medium_holds() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let a_last = slice_at(&s, 0, 1);
            assert_eq!(a_last + 1, k);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            drop(ready(outcome));
            store.files.truncate(k as usize); // slice K never reached the tape
            store.syncs.truncate(k as usize);
            let interrupted = crashed_after_the_warning(&s);
            let mut store = NoDataWrites {
                inner: store,
                planned_seal: planned_seal(&s),
            };
            let ready = resume_to_ready(&s, interrupted, &mut store);
            assert_eq!(
                ready.ending(),
                Ending::Short {
                    ended_after: a_last
                }
            );
            assert_eq!(
                positions(&s, 1)[0],
                (i64::from(k), "pending".to_string()),
                "K is not on the medium"
            );
            let pending = ready.seal(&mut store).unwrap();
            assert_eq!(store.inner.files.len() as u32, k + 1, "the seal at K");
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(
                done.ending,
                Ending::Short {
                    ended_after: a_last
                }
            );
            assert_eq!(
                rows(&s),
                [row("a", "completed", "current")],
                "b and c were planned and not written: no row"
            );
            assert_eq!(volume(&s).1, Some(i64::from(a_last)));
        }

        /// A seal torn by the crash and closed by st's filemark on close is
        /// a file at K+1 that is no seal: resume writes the seal there,
        /// replacing it.
        #[test]
        fn a_resume_after_the_warning_replaces_a_torn_seal() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            drop(ready(outcome));
            store
                .files
                .push(b"[seal]\nvolume = \"SHORT01\"\nlayout_ver".to_vec());
            store.syncs.push(false);
            let interrupted = crashed_after_the_warning(&s);
            let mut store = NoDataWrites {
                inner: store,
                planned_seal: planned_seal(&s),
            };
            let ready = resume_to_ready(&s, interrupted, &mut store);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            ready.seal(&mut store).unwrap();
            assert_eq!(store.inner.files.len() as u32, k + 2);
            assert_eq!(
                parsed_seal(&store.inner.files[k as usize + 1]).ended_after,
                Some(u64::from(k))
            );
        }

        /// The medium holds nothing past File 3: a seal now would end the
        /// tape inside its metadata, so resume aborts (W6).
        #[test]
        fn a_resume_after_the_warning_aborts_when_the_medium_holds_no_data_slice() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            drop(ready(outcome));
            store.files.truncate(4);
            store.syncs.truncate(4);
            let interrupted = crashed_after_the_warning(&s);
            let outcome = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap();
            let ResumeOutcome::Aborted(a) = outcome else {
                panic!("expected Aborted");
            };
            assert!(a.reason.contains("W6"), "{}", a.reason);
            assert_eq!(store.files.len(), 4, "nothing written");
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
        }

        /// A short-sealed tape, sealed by this session, whose process died
        /// before `sealed_at` was recorded. Its File 0 requires `short-seal`
        /// (every 1.6.0 File 0). Returns the session ready to resume, its
        /// tape and K.
        fn sealed_short_unrecorded() -> (Short, InterruptedSession, MemStore, u32) {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            ready(outcome).seal(&mut store).unwrap();
            store.files[0] = requiring_short_seal(&store.files[0]);
            let interrupted = crashed_after_the_warning(&s);
            (s, interrupted, store, k)
        }

        /// Step 2: the tape is sealed short and `sealed_at` was never
        /// recorded. Resume locates the seal at K+1 (rule 6), takes K from
        /// its bytes, records `sealed_at` and `ended_after`, and re-enters
        /// confirm: it never writes.
        #[test]
        fn a_resume_finds_its_own_short_seal_and_reconfirms_it() {
            let (s, interrupted, store, k) = sealed_short_unrecorded();
            let mut store = NoWriteStore(store);
            let outcome = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap();
            let ResumeOutcome::Confirming(pending) = outcome else {
                panic!("a resume of its own short-sealed tape re-enters confirm");
            };
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert!(pending.readback_past_warning());
            let (sealed_at, ended_after): (Option<String>, Option<i64>) = s
                .conn
                .query_row(
                    "SELECT sealed_at, ended_after FROM volumes WHERE id = ?1",
                    params![s.volume_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert!(sealed_at.is_some(), "recorded from the seal");
            assert_eq!(ended_after, Some(i64::from(k)), "recorded with it");
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.unwritten_units, ["c"]);
        }

        /// #649 P5, before the planned position (ADR-0012 item 345): the
        /// same tape as the test above, its short seal at K+1 stating a
        /// feature this tapectl does not know (§1.2 rule 1). Rule 6 accepts
        /// it there (it may be a newer tapectl's sealed tape), and it gets
        /// the one handling a seal this tapectl must not interpret gets at
        /// the planned position: the resume refuses and names the seal's
        /// requirement, in the readers' words. Before #649 it quarantined.
        /// Nothing is written, nothing is recorded.
        #[test]
        fn a_resume_refuses_a_short_seal_it_must_not_interpret_and_never_quarantines() {
            let (s, interrupted, mut store, k) = sealed_short_unrecorded();
            let at = k as usize + 1;
            // The same length, so the file's blocks are unchanged.
            let text = String::from_utf8_lossy(&store.files[at]).into_owned();
            assert!(text.contains("requires = [\"mlkem768x25519\"]"), "{text}");
            let text = text.replacen(
                "requires = [\"mlkem768x25519\"]",
                "requires = [\"future-feature\"]",
                1,
            );
            assert_eq!(text.len(), store.files[at].len());
            store.files[at] = text.into_bytes();
            let why = parsed_seal(&store.files[at])
                .refusal()
                .expect("this tapectl must not interpret it");
            assert!(why.contains("\"future-feature\""), "{why}");

            let mut store = NoWriteStore(store);
            let err = match interrupted.resume_checking(
                &s.conn,
                &s.keys,
                SliceCheck::Size,
                &mut store,
                || false,
            ) {
                Err(e) => e.to_string(),
                Ok(ResumeOutcome::Quarantined(q)) => {
                    panic!(
                        "expected the resume to refuse, got Quarantined: {:?}",
                        q.reason
                    )
                }
                Ok(ResumeOutcome::Confirming(_)) => {
                    panic!("expected the resume to refuse, got Confirming")
                }
                Ok(_) => panic!("expected the resume to refuse"),
            };
            assert_eq!(
                err,
                format!(
                    "volume resume: {why}. Nothing was written; the session stays \
                     `interrupted`."
                ),
                "the readers' words, verbatim, in resume's frame"
            );
            assert_eq!(volume(&s), ("initialized".into(), None, "ok".into()));
            let sealed_at: Option<String> = s
                .conn
                .query_row(
                    "SELECT sealed_at FROM volumes WHERE id = ?1",
                    params![s.volume_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(sealed_at, None, "a refused seal is never recorded");
            assert!(
                rows(&s).iter().all(|(_, w, _)| w == "interrupted"),
                "{:?}",
                rows(&s)
            );
        }

        /// Step 1: `sealed_at` and `ended_after` are recorded, and the seal
        /// does not read just now (the drive): the resume re-enters confirm
        /// with the RECORDED ending, never writing — and once the seal reads,
        /// that confirm seals short.
        #[test]
        fn a_resume_of_a_recorded_short_seal_confirms_with_the_recorded_ending() {
            let (s, interrupted, store, k) = sealed_short_unrecorded();
            s.conn
                .execute(
                    "UPDATE volumes SET sealed_at = datetime('now'), ended_after = ?2 WHERE id = ?1",
                    params![s.volume_id, k],
                )
                .unwrap();
            // Rehydrated after the record, as a real resume would be.
            drop(interrupted);
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let mut failing = SealReadFails {
                inner: store,
                position: k + 1,
            };
            let ResumeOutcome::Confirming(pending) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut failing, || false)
                .unwrap()
            else {
                panic!("a recorded seal re-enters confirm");
            };
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert!(pending.readback_past_warning(), "the event is recorded");
            let mut store = failing.inner;
            assert_eq!(store.files.len() as u32, k + 2, "nothing written");
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Short { ended_after: k });
            assert_eq!(
                volume(&s),
                ("sealed".into(), Some(i64::from(k)), "ok".into())
            );
        }

        /// A short-sealed cartridge on a MemStore: files 0 to K of a plan
        /// whose seal is planned at `m`, the short seal at K+1, File 0
        /// identifying `label`/`uuid` and requiring `requires`.
        fn short_sealed_cartridge(
            label: &str,
            uuid: &str,
            k: u32,
            m: u32,
            file0: &str,
        ) -> MemStore {
            let mut store = MemStore::new(BS as usize);
            let thunk = contact_id_thunk_bytes(label, uuid, m as i32 + 1);
            let thunk = match file0 {
                "short-seal" => requiring_short_seal(&thunk),
                "nothing" => {
                    let text = String::from_utf8_lossy(format::without_nul_padding(&thunk));
                    assert!(text.contains("\nrequires = [\"mlkem768x25519\"]\n"));
                    text.into_owned().into_bytes()
                }
                other => panic!("{other}"),
            };
            put_file(&mut store, 0, thunk);
            for p in 1..=k {
                put_file(&mut store, p as usize, vec![p as u8; 64]);
            }
            put_file(
                &mut store,
                k as usize + 1,
                fixture_short_seal(label, k, "deadbeef"),
            );
            store
        }

        /// `probe_seal` finds the short seal by rule 6 — the last file, at
        /// K+1, where File 0's pointer (M) is past end of data — so the
        /// contact check reports the tape sealed, at K+1. Before #420 this
        /// tape read as `Matches` (no seal at M).
        #[test]
        fn the_contact_check_sees_a_short_sealed_tape_as_sealed() {
            let (k, m) = (6, 12);
            let mut store = short_sealed_cartridge(CONTACT_LABEL, CONTACT_UUID, k, m, "short-seal");
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, None),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                },
                "File 0's own pointer finds it"
            );

            // File 0 unreadable: the seal's own `requires` suffices (rule 6).
            let mut store = unreadable_at(
                short_sealed_cartridge(CONTACT_LABEL, CONTACT_UUID, k, m, "short-seal"),
                0,
            );
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );

            // Rule 6 (`volume-format-v3.md` §1.2) asks no `requires` entry of
            // a Layout 3 tape (D1), only that the seal counts the medium: a
            // seal at K+1 that seals a tape ending a file earlier is no seal.
            let mut store = short_sealed_cartridge(CONTACT_LABEL, CONTACT_UUID, k, m, "nothing");
            store.files[k as usize + 1] = fixture_short_seal(CONTACT_LABEL, k - 1, "deadbeef");
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::Matches
            );

            // The positive control: the same tape, its seal gone, is
            // unsealed.
            let mut store = short_sealed_cartridge(CONTACT_LABEL, CONTACT_UUID, k, m, "short-seal");
            store.files.truncate(k as usize + 1);
            store.syncs.truncate(k as usize + 1);
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::Matches
            );
        }

        /// The ADR-0003 hole #420 closes: a FOREIGN short-sealed cartridge
        /// under a fresh write. Its File 0 is not this volume's — the
        /// mismatch `--force` may override — but the contact check finds its
        /// short seal first and reports `AlreadySealed`, which no flag
        /// reaches (`write::decide_fresh_write_contact`,
        /// `decide_fresh_write_contact_already_sealed_refuses_even_with_force`).
        /// The caller's seal position is its own new Layout's, unrelated to
        /// the tape. The positive control: without the seal it is the plain
        /// mismatch.
        #[test]
        fn force_cannot_reach_a_foreign_short_sealed_cartridge() {
            let (k, m) = (6, 12);
            let foreign = "00000000-0000-0000-0000-000000000000";
            let mut store = short_sealed_cartridge("WRONGVOL", foreign, k, m, "short-seal");
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(30)),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );
            let mut store = short_sealed_cartridge("WRONGVOL", foreign, k, m, "short-seal");
            store.files.truncate(k as usize + 1);
            store.syncs.truncate(k as usize + 1);
            assert!(matches!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(30)),
                ContactOutcome::IdentityMismatch { .. }
            ));
        }

        /// A seal before the planned position that this tapectl must not
        /// interpret (a feature it does not know) still refuses a write: it
        /// may be a newer tapectl's sealed tape (ADR-0003 fails closed).
        #[test]
        fn a_seal_this_tapectl_cannot_read_before_the_planned_position_still_refuses() {
            let (k, m) = (6, 12);
            let mut store = short_sealed_cartridge(CONTACT_LABEL, CONTACT_UUID, k, m, "nothing");
            let seal = String::from_utf8(store.files[k as usize + 1].clone())
                .unwrap()
                .replacen(
                    "requires = [\"mlkem768x25519\"]",
                    "requires = [\"unknown-feature\"]",
                    1,
                );
            store.files[k as usize + 1] = seal.into_bytes();
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );
        }

        // ── spanning (#478, tapectl 1.7.0) ──

        /// File 0's `requires`, as the tape holds it.
        fn file0_requires(store: &MemStore) -> Vec<String> {
            format::parse_id_thunk_claims(&String::from_utf8_lossy(format::without_nul_padding(
                &store.files[0],
            )))
            .unwrap()
            .requires
        }

        /// `writes.write_verified` of unit `unit`'s row on `s`'s volume.
        fn write_verified(s: &Short, unit: usize) -> bool {
            s.conn
                .query_row(
                    "SELECT write_verified FROM writes WHERE volume_id = ?1 AND stage_set_id = ?2",
                    params![s.volume_id, s.units[unit].stage_set_id],
                    |r| r.get(0),
                )
                .unwrap()
        }

        /// The positions of unit `unit`'s row on `s`'s volume only.
        fn positions_here(s: &Short, unit: usize) -> Vec<(i64, String)> {
            s.conn
                .prepare(
                    "SELECT CAST(wp.position AS INTEGER), wp.status FROM write_positions wp
                     JOIN writes w ON w.id = wp.write_id
                     WHERE w.stage_set_id = ?1 AND w.volume_id = ?2 ORDER BY 1",
                )
                .unwrap()
                .query_map(params![s.units[unit].stage_set_id, s.volume_id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        fn range(unit: &str, first_slice: i64, last_slice: i64) -> RangeUnit {
            RangeUnit {
                unit: unit.to_string(),
                first_slice,
                last_slice,
            }
        }

        /// Unit `b`'s three slices may span, after a whole `a` and before a
        /// whole `c`.
        fn a_span_between_whole_units() -> Short {
            span_fixture(
                &[
                    ("a", &[SLICE, SLICE]),
                    ("b", &[SLICE, SLICE, SLICE]),
                    ("c", &[SLICE]),
                ],
                &["b"],
            )
        }

        /// The early warning inside a spannable set (item 121, X2): the slice
        /// in flight finishes, the tape seals short after it, and the set is
        /// a `range` — its written positions are at or before K, the one
        /// after K stays `pending`. Its version is on no other tape, so it
        /// stays `staged` (item 128). The whole unit after it is cut as in
        /// 1.6.0. The seal states the two features File 0 states (item 124),
        /// and the operator's report and the event's details name the range
        /// with its slice run.
        #[test]
        fn the_early_warning_inside_a_spannable_set_records_a_range() {
            let s = a_span_between_whole_units();
            let k = slice_at(&s, 1, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert_eq!(file0_requires(&store), layout::REQUIRES);
            let seal = parsed_seal(&store.files[k as usize + 1]);
            assert_eq!(seal.requires, file0_requires(&store), "item 124");
            assert_eq!(seal.ended_after, Some(u64::from(k)));
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.range_units, [range("b", 1, 2)]);
            assert_eq!(done.unwritten_units, ["c"]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "range", "staged")
                ]
            );
            assert_eq!(
                positions_here(&s, 1),
                [
                    (i64::from(k) - 1, "written".to_string()),
                    (i64::from(k), "written".to_string()),
                    (i64::from(k) + 1, "pending".to_string())
                ]
            );
            assert!(!write_verified(&s, 1), "a quick confirm verifies nothing");
            assert_eq!(
                volume(&s),
                ("sealed".into(), Some(i64::from(k)), "ok".into())
            );

            let report = done.short_ending_report().unwrap();
            assert!(report.contains("b (slices 1-2)"), "{report}");
            assert!(report.contains("same generation"), "{report}");
            assert!(
                report.contains("Planned and not written (still staged): c."),
                "{report}"
            );
            let details: serde_json::Value =
                serde_json::from_str(&done.write_completed_details().unwrap()).unwrap();
            assert_eq!(
                details,
                serde_json::json!({
                    "ending": "short",
                    "ended_after": k,
                    "unwritten_units": ["c"],
                    "range_units": [{"unit": "b", "first_slice": 1, "last_slice": 2}],
                })
            );
        }

        /// A spannable set planned whole on a tape that seals full is
        /// `completed` (item 93's middle tape) and promoted, and the full seal
        /// states both features. Before X7 this write failed at the seal: the
        /// one-feature seal was 12 bytes shorter than the two-feature
        /// placeholder `build` sized. A full confirm marks it verified.
        #[test]
        fn a_spannable_set_whole_on_a_full_tape_is_completed() {
            let s = span_fixture(&[("a", &[SLICE]), ("b", &[SLICE, SLICE])], &["b"]);
            let m = planned_seal(&s);
            let mut store = MemStore::new(SBS as usize);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Full);
            let seal = parsed_seal(&store.files[m as usize]);
            assert_eq!(seal.file_count as u32, m + 1, "the full seal");
            assert_eq!(seal.requires, layout::REQUIRES);
            assert_eq!(file0_requires(&store), layout::REQUIRES);
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Integrity)
                    .unwrap(),
            );
            assert!(done.range_units.is_empty() && done.unwritten_units.is_empty());
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "completed", "current")
                ]
            );
            assert!(write_verified(&s, 1));
            assert_eq!(done.write_completed_details(), None, "1.6.0's full event");
        }

        /// A spannable set can be whole on a short tape
        /// (`layout-session.md`, "A write that may span"): the warning comes
        /// in the whole unit after it, so every slice of the set is at or
        /// before K and its row is `completed`, promoted as today, on a short
        /// seal that states both features.
        #[test]
        fn a_set_wholly_before_the_warning_is_completed_on_a_short_tape() {
            let s = span_fixture(&[("b", &[SLICE, SLICE]), ("c", &[SLICE, SLICE])], &["b"]);
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert_eq!(
                parsed_seal(&store.files[k as usize + 1]).requires,
                layout::REQUIRES
            );
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.range_units, [range("c", 1, 1)]);
            assert!(done.unwritten_units.is_empty());
            assert_eq!(
                rows(&s),
                [
                    row("b", "completed", "current"),
                    row("c", "range", "staged")
                ]
            );
        }

        /// The early warning before a spannable set's first slice: the tape
        /// holds none of it, so it is `cut` (X2), like a whole unit. The tape
        /// still states `spanning`: the fence follows the plan
        /// (`volume-format-v3.md` §1.2).
        #[test]
        fn the_early_warning_before_a_sets_first_slice_leaves_it_unwritten() {
            let s = span_fixture(&[("a", &[SLICE, SLICE]), ("b", &[SLICE, SLICE])], &["b"]);
            let k = slice_at(&s, 0, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Short { ended_after: k });
            assert_eq!(
                parsed_seal(&store.files[k as usize + 1]).requires,
                layout::REQUIRES
            );
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert!(done.range_units.is_empty());
            assert_eq!(done.unwritten_units, ["b"]);
            assert_eq!(
                rows(&s),
                [row("a", "completed", "current")],
                "b was planned and not written: no row"
            );
            assert!(!done.short_ending_report().unwrap().contains("range"));
        }

        /// The tail of a span on a second tape (item 93's tape 3, item 128):
        /// tape 1 ends in the range 1..2 of `b`; tape 2 plans only slice 3
        /// (its span lists all three) and seals full. Its row is a `range` —
        /// a fully written tail is still not the whole set — and its seal
        /// promotes the version, because every slice is now on a sealed
        /// volume. Tape 1 alone left it `staged`.
        #[test]
        fn a_fully_written_tail_is_a_range_and_its_seal_promotes_the_version() {
            let s = span_fixture(&[("b", &[SLICE, SLICE, SLICE])], &["b"]);
            let k = slice_at(&s, 0, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let first = sealed(
                ready(outcome)
                    .seal(&mut store)
                    .unwrap()
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(first.range_units, [range("b", 1, 2)]);
            assert_eq!(rows(&s), [row("b", "range", "staged")]);

            let b = s.units[0].clone();
            let tail = BuildUnit {
                slices: b.slices[2..].to_vec(),
                ..b
            };
            let (s, _first_session) = next_tape(s, "SHORT02", vec![tail]);
            let m = planned_seal(&s);
            let mut store = MemStore::new(SBS as usize);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert_eq!(pending.ending(), Ending::Full);
            assert_eq!(
                parsed_seal(&store.files[m as usize]).requires,
                file0_requires(&store)
            );
            assert_eq!(file0_requires(&store), layout::REQUIRES);
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.range_units, [range("b", 3, 3)]);
            assert_eq!(rows(&s), [row("b", "range", "current")]);
            assert_eq!(
                positions_here(&s, 0),
                [(i64::from(m) - 1, "written".to_string())]
            );
            let details: serde_json::Value =
                serde_json::from_str(&done.write_completed_details().unwrap()).unwrap();
            assert_eq!(
                details,
                serde_json::json!({
                    "ending": "full",
                    "range_units": [{"unit": "b", "first_slice": 3, "last_slice": 3}],
                })
            );
        }

        /// Item 128 in the other order: tape 2's tail is confirmed while
        /// tape 1 (which holds 1..2) is sealed on the medium but not yet in
        /// the catalog. Tape 2's range does not promote the version; tape
        /// 1's confirm, the last of the two, does.
        #[test]
        fn a_spanning_version_is_promoted_only_at_the_last_of_its_seals() {
            let s = span_fixture(&[("b", &[SLICE, SLICE, SLICE])], &["b"]);
            let k = slice_at(&s, 0, 1);
            let mut first_store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut first_store);
            let first_pending = ready(outcome).seal(&mut first_store).unwrap();
            let first_volume = s.volume_id;

            let b = s.units[0].clone();
            let tail = BuildUnit {
                slices: b.slices[2..].to_vec(),
                ..b
            };
            let (s, _first_session) = next_tape(s, "SHORT02", vec![tail]);
            let mut store = MemStore::new(SBS as usize);
            let (s, outcome) = execute(s, &mut store);
            sealed(
                ready(outcome)
                    .seal(&mut store)
                    .unwrap()
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(
                rows(&s),
                [row("b", "range", "staged")],
                "slices 1 and 2 are on no sealed volume yet"
            );

            let done = sealed(
                first_pending
                    .confirm(&s.conn, &mut first_store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.volume_id, first_volume);
            assert_eq!(done.range_units, [range("b", 1, 2)]);
            assert_eq!(
                rows(&s),
                [row("b", "range", "current")],
                "every slice is on a sealed volume once tape 1 is"
            );
        }

        /// A crash after the warning inside a spannable set, before the seal
        /// (`layout-session.md`, "Resume after a crash past the warning"
        /// step 3): the rehydrated session seals short at K+1 stating the
        /// two features its frozen File 0 states, and confirm records the
        /// range from the plan (a unit with some slices written and some not).
        #[test]
        fn a_resume_after_a_crash_past_the_warning_records_the_range() {
            let s = a_span_between_whole_units();
            let k = slice_at(&s, 1, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            drop(ready(outcome)); // the crash: no seal
            let interrupted = crashed_after_the_warning(&s);
            let mut store = NoDataWrites {
                inner: store,
                planned_seal: planned_seal(&s),
            };
            let ready = resume_to_ready(&s, interrupted, &mut store);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            let pending = ready.seal(&mut store).unwrap();
            assert_eq!(
                parsed_seal(&store.inner.files[k as usize + 1]).requires,
                layout::REQUIRES
            );
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.range_units, [range("b", 1, 2)]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "range", "staged")
                ]
            );
            assert_eq!(warning_events(&s).len(), 1, "no second event");
        }

        /// The seal's `requires` is File 0's (item 124, X7), for both
        /// endings and both fences: one feature on a tape whose plan holds no
        /// spannable set, two on one that does.
        #[test]
        fn the_seals_requires_is_file_0s_full_or_short_one_or_two_features() {
            for (spannable, warned) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let what = format!("spannable {spannable}, warned {warned}");
                let spans: &[&str] = if spannable { &["b"] } else { &[] };
                let s = span_fixture(&[("a", &[SLICE, SLICE]), ("b", &[SLICE, SLICE])], spans);
                let mut store = if warned {
                    warning_in(&s, slice_at(&s, 0, 1))
                } else {
                    MemStore::new(SBS as usize)
                };
                let m = planned_seal(&s);
                let (s, outcome) = execute(s, &mut store);
                let pending = ready(outcome).seal(&mut store).unwrap();
                let at = pending.ending().seal_position(m);
                assert_eq!(
                    matches!(pending.ending(), Ending::Short { .. }),
                    warned,
                    "{what}"
                );
                let expected = layout::REQUIRES;
                assert_eq!(file0_requires(&store), expected, "{what}");
                assert_eq!(
                    parsed_seal(&store.files[at as usize]).requires,
                    expected,
                    "{what}"
                );
                sealed(
                    pending
                        .confirm(&s.conn, &mut store, Tier::Navigable)
                        .unwrap(),
                );
            }
        }

        /// The seal never guesses its features: a frozen File 0 that does not
        /// parse fails the seal before its first block. The positive control
        /// is every other test here, whose frozen File 0 reads.
        #[test]
        fn a_frozen_file_0_that_does_not_parse_fails_the_seal_before_writing_it() {
            let s = a_span_between_whole_units();
            let mut store = MemStore::new(SBS as usize);
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            let file0 = s
                .built
                .layout
                .entries
                .iter()
                .find_map(|e| match (&e.kind, &e.source) {
                    (ZoneKind::IdThunk, ContentSource::Materialized(path)) => Some(path.clone()),
                    _ => None,
                })
                .unwrap();
            std::fs::write(&file0, b"not an id thunk").unwrap();
            let before = store.files.len();
            let err = ready.seal(&mut store).err().expect("the seal is refused");
            assert!(err.to_string().contains("frozen File 0"), "{err}");
            assert_eq!(store.files.len(), before, "nothing written");
        }

        /// Item 114 on a span tape: the quick confirm still reads back the
        /// slice at `ended_after`, so a refused block the drive kept is caught
        /// there, and no row becomes a range over it.
        #[test]
        fn the_readback_past_the_warning_is_unchanged_on_a_span_tape() {
            let s = a_span_between_whole_units();
            let k = slice_at(&s, 1, 1);
            let mut store = warning_in(&s, k).with_refused_blocks_written();
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            assert!(pending.readback_past_warning());
            let outcome = pending
                .confirm(&s.conn, &mut store, Tier::Navigable)
                .unwrap();
            assert!(matches!(outcome, ConfirmOutcome::Quarantined(_)));
            assert!(rows(&s).iter().all(|(_, w, _)| w == "aborted"));
        }

        /// A write with no unit that may span is 1.6.0's, row for row and
        /// byte for byte where it is deterministic: no row may span, File 0
        /// and the seal state `short-seal` alone, the rows split
        /// completed/cut, no range is named, and the event's details are
        /// 1.6.0's bytes, which `write::write_completed_details` now passes on.
        #[test]
        fn a_short_write_names_its_range_and_its_unwritten_units_in_its_details() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            let seal_text = String::from_utf8(store.files[k as usize + 1].clone()).unwrap();
            assert!(
                seal_text.contains("\nrequires = [\"mlkem768x25519\"]\n")
                    && !seal_text.contains("spanning"),
                "{seal_text}"
            );
            assert_eq!(file0_requires(&store), layout::REQUIRES);
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.range_units, [range("b", 1, 1)]);
            assert_eq!(
                rows(&s),
                [
                    row("a", "completed", "current"),
                    row("b", "range", "staged")
                ]
            );
            // The event's details (ADR-0012 item 288): the ending, the units
            // planned and not written, and the ranges.
            let Ending::Short { ended_after } = done.ending else {
                panic!("a short seal");
            };
            let details = serde_json::json!({
                "ending": "short",
                "ended_after": ended_after,
                "unwritten_units": ["c"],
                "range_units": [{"unit": "b", "first_slice": 1, "last_slice": 1}],
            })
            .to_string();
            assert_eq!(done.write_completed_details(), Some(details.clone()));
            assert_eq!(
                crate::volume::write::write_completed_details(&done),
                Some(details)
            );
            let report = done.short_ending_report().unwrap();
            assert!(report.contains("Held here as a range"), "{report}");
            // #597 7-2: a range is not a copy on its own (§5.3), so a report
            // that lists one never says every unit before the warning counts.
            assert!(
                !report
                    .contains("Every unit wholly before it is on this tape and counts as a copy"),
                "{report}"
            );
            assert!(report.contains("counts no copy on its own"), "{report}");
            assert!(
                report.contains("Planned and not written (still staged): c."),
                "{report}"
            );

            // And a full seal: no details, as before 1.6.0.
            let s = three_units();
            let mut store = MemStore::new(SBS as usize);
            let (s, outcome) = execute(s, &mut store);
            let done = sealed(
                ready(outcome)
                    .seal(&mut store)
                    .unwrap()
                    .confirm(&s.conn, &mut store, Tier::Navigable)
                    .unwrap(),
            );
            assert_eq!(done.write_completed_details(), None);
            assert_eq!(crate::volume::write::write_completed_details(&done), None);
        }

        /// `range` is terminal like `cut` (item 121): an Inconclusive
        /// confirm's `interrupted` never overwrites a `range` row, and
        /// `mark_writes` never writes over one.
        #[test]
        fn an_inconclusive_confirm_never_overwrites_a_range_row() {
            let s = a_span_between_whole_units();
            let k = slice_at(&s, 1, 1);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let pending = ready(outcome).seal(&mut store).unwrap();
            s.conn
                .execute(
                    "UPDATE writes SET status = 'range' WHERE stage_set_id = ?1",
                    params![s.units[1].stage_set_id],
                )
                .unwrap();
            let mut failing = unreadable_at(store, 3);
            let outcome = pending
                .confirm(&s.conn, &mut failing, Tier::Navigable)
                .unwrap();
            assert!(matches!(outcome, ConfirmOutcome::Inconclusive(_)));
            assert_eq!(
                rows(&s).into_iter().map(|(_, w, _)| w).collect::<Vec<_>>(),
                ["interrupted", "range", "interrupted"]
            );
            let ids: Vec<(i64, i64)> = s
                .conn
                .prepare("SELECT id, snapshot_id FROM writes WHERE volume_id = ?1 ORDER BY id")
                .unwrap()
                .query_map(params![s.volume_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            mark_writes(&s.conn, &ids, "aborted").unwrap();
            assert_eq!(rows(&s)[1].1, "range");
        }

        /// The contact check sees a span tape sealed, short or full: its
        /// File 0 and its seal state both features (the fixtures' feature
        /// variants), and rule 6 accepts the short seal before the planned
        /// position because the tape requires `short-seal` among them.
        #[test]
        fn the_contact_check_sees_a_span_tape_sealed_short_or_full() {
            let (k, m) = (6, 12);
            let file0 = |total_files: i32| -> Vec<u8> {
                let thunk = layout::generate_file0_requiring(
                    &layout::File0Params {
                        label: CONTACT_LABEL,
                        uuid: CONTACT_UUID,
                        media_type: "LTO-6",
                        tapectl_version: "0.1.0-test",
                        nominal_capacity: 1,
                        mam_capacity: 1,
                        total_files,
                        mam_manufacturer: "",
                        mam_serial: "",
                        mam_length: 0,
                        mam_loads: 0,
                        created_at: "2026-10-23T00:00:00Z",
                        cartridge_identity_source: None,
                    },
                    layout::REQUIRES,
                );
                thunk.into_bytes()
            };

            let mut store = MemStore::new(BS as usize);
            put_file(&mut store, 0, file0(m as i32 + 1));
            for p in 1..=k {
                put_file(&mut store, p as usize, vec![p as u8; 64]);
            }
            put_file(
                &mut store,
                k as usize + 1,
                fixture_short_seal_requiring(CONTACT_LABEL, k, "deadbeef", layout::REQUIRES),
            );
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );

            let mut store = MemStore::new(BS as usize);
            put_file(&mut store, 0, file0(m as i32 + 1));
            for p in 1..m {
                put_file(&mut store, p as usize, vec![p as u8; 64]);
            }
            put_file(
                &mut store,
                m as usize,
                fixture_seal_requiring(CONTACT_LABEL, m, "deadbeef", layout::REQUIRES),
            );
            assert_eq!(
                check_tape_contact(&mut store, CONTACT_LABEL, CONTACT_UUID, Some(m)),
                ContactOutcome::AlreadySealed { seal_position: m }
            );
            assert_eq!(
                parsed_seal(&store.files[m as usize]).requires,
                layout::REQUIRES
            );
        }

        /// Issue #541: a session whose `writes` rows are split, some
        /// `aborted` and the rest `interrupted` (what a stop part-way
        /// through a per-row abort marking left, after the sweep), seeded
        /// directly. `rehydrate` adopted the `interrupted` subset with the
        /// whole frozen Layout: a slice of an `aborted` row before the
        /// cursor panicked at `run_entries`' `.expect`, on every resume, and
        /// one after it let the session seal with those units on the tape
        /// and not counted. Now the resume refuses the split by name, with
        /// the way on, before the tape is touched.
        #[test]
        fn a_split_session_is_refused_by_name_never_adopted_as_a_subset() {
            for aborted in [0usize, 2] {
                let s = three_units();
                let mut store = MemStore::new(SBS as usize);
                let (s, outcome) = execute(s, &mut store);
                let _ = ready(outcome);
                for (n, unit) in s.units.iter().enumerate() {
                    s.conn
                        .execute(
                            "UPDATE writes SET status = ?1 WHERE stage_set_id = ?2",
                            params![
                                if n == aborted {
                                    "aborted"
                                } else {
                                    "interrupted"
                                },
                                unit.stage_set_id
                            ],
                        )
                        .unwrap();
                }
                assert_eq!(
                    resume_admission(&s.conn, s.volume_id).unwrap(),
                    ResumeAdmission::Interrupted,
                    "premise: resume would try to adopt it"
                );

                let msg = match InterruptedSession::rehydrate(&s.conn, s.volume_id) {
                    Err(e) => e.to_string(),
                    Ok(Some(_)) => {
                        panic!("a split session (row {aborted} aborted) was adopted as a subset")
                    }
                    Ok(None) => panic!("a split session must be refused, not ignored"),
                };
                assert!(msg.contains("SHORT01"), "{msg}");
                assert!(msg.contains("split"), "{msg}");
                assert!(
                    msg.contains("aborted") && msg.contains("interrupted"),
                    "{msg}"
                );
                assert!(msg.contains("Nothing was written"), "{msg}");
                crate::cli::remedy_commands::assert_names_parsing_commands(
                    &msg,
                    &[],
                    &[
                        "tapectl volume abort SHORT01",
                        "tapectl volume write SHORT01",
                    ],
                );
            }
        }

        // ── #531: a resume after a recorded warning, when a refusal under
        //    Logical Block Protection came after it (ADR-0012 items 174, 186) ──

        /// Each slice position's catalog status, in position order.
        fn position_statuses(s: &Short) -> Vec<(u32, String)> {
            s.conn
                .prepare(
                    "SELECT CAST(position AS INTEGER), status FROM write_positions
                     ORDER BY CAST(position AS INTEGER)",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        /// The tier each of the volume's confirms recorded, in order.
        fn confirm_tiers(s: &Short) -> Vec<String> {
            s.conn
                .prepare(
                    "SELECT verify_type FROM verification_sessions WHERE volume_id = ?1
                     ORDER BY id",
                )
                .unwrap()
                .query_map(params![s.volume_id], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        /// #531's run, up to the stop: `three_units` with Logical Block
        /// Protection armed and the early warning in `b`'s first slice (K),
        /// so the session records the warning and is ready to seal short at
        /// K+1. The seal's write then surfaces a refusal of `a`'s first slice
        /// (e0; st and the drive write behind), item 174 returns there and
        /// re-sends, and the drive refuses `a`'s second slice (e) as it is
        /// re-sent: the run's second refusal, so the session stops resumable
        /// with e and every later position `pending`. The process is gone:
        /// its rows are swept to `interrupted`. With `torn`, the device's
        /// close wrote a filemark after what the drive kept of e, so the
        /// medium counts a torn file e (the real drive's way; a MemStore
        /// keeps only whole files). Returns the session, the cartridge, K,
        /// e0 and e.
        fn refused_after_the_warning(torn: bool) -> (Short, MemStore, u32, u32, u32) {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let (e0, e) = (slice_at(&s, 0, 0), slice_at(&s, 0, 1));
            assert!(e0 < e && e < k, "premise: both refused files before K");
            let mut store = warning_in(&s, k).with_protection(Protection::Lbp { reads: true });
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            let mut store = store
                .with_lbp_refusal(LbpRefusalAt::deferred(e0, 0, k + 1))
                .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e));
            let err = match ready.seal_with_retry(&s.conn, &mut store) {
                Err(e) => e,
                Ok(_) => panic!("the re-send's refusal must stop the session before its seal"),
            };
            assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
            assert_eq!(store.files.len() as u32, e, "the drive kept files before e");
            assert!(
                position_statuses(&s)
                    .iter()
                    .all(|(p, st)| (*p < e) == (st == "written")),
                "e and every later position pending: {:?}",
                position_statuses(&s)
            );
            s.conn
                .execute(
                    "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                    params![s.volume_id],
                )
                .unwrap();
            if torn {
                store.files.push(vec![0x5a; SBS as usize]);
                store.syncs.push(false);
            }
            (s, store, k, e0, e)
        }

        /// #531: the resume re-sends from the first `pending` position at or
        /// before K (bounded by the medium too) before it seals, so the tape
        /// seals short at K+1 as the warning decided, with every file at or
        /// before it whole, and its confirm is the full one (item 186)
        /// although the quick one was asked. Before, the resume sealed from
        /// the medium alone: with a torn file e counted, short after it, and
        /// the sealed tape never confirmed; without, short after e-1, cutting
        /// units whose slices were staged and re-sendable.
        #[test]
        fn a_resume_after_a_refusal_past_the_warning_resends_before_it_seals() {
            for torn in [true, false] {
                let (s, mut store, k, _, e) = refused_after_the_warning(torn);
                let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap();
                let ResumeOutcome::Ready(ready) = interrupted
                    .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                    .unwrap()
                else {
                    panic!("torn={torn}: the resume re-sends and is ready to seal");
                };
                assert_eq!(
                    ready.ending(),
                    Ending::Short { ended_after: k },
                    "torn={torn}: the seal goes where the warning decided"
                );
                assert_eq!(store.files.len() as u32, k + 1, "torn={torn}: 0 to K");
                let pending = ready.seal_with_retry(&s.conn, &mut store).unwrap();
                assert_eq!(
                    store.files.len() as u32,
                    k + 2,
                    "torn={torn}: the seal at K+1"
                );
                let done = sealed(
                    pending
                        .confirm(&s.conn, &mut store, Tier::write_confirm(false))
                        .unwrap(),
                );
                assert_eq!(done.ending, Ending::Short { ended_after: k });
                assert_eq!(confirm_tiers(&s), ["full"], "torn={torn}: item 186");
                assert_eq!(
                    rows(&s),
                    [
                        row("a", "completed", "current"),
                        row("b", "range", "staged"),
                    ],
                    "torn={torn}"
                );
                assert_eq!(
                    volume(&s),
                    ("sealed".into(), Some(i64::from(k)), "ok".into())
                );
                assert!(
                    position_statuses(&s)
                        .iter()
                        .filter(|(p, _)| *p >= e && *p <= k)
                        .all(|(_, st)| st == "written"),
                    "torn={torn}: e to K written again: {:?}",
                    position_statuses(&s)
                );
            }
        }

        #[test]
        fn a_seal_refusal_after_the_resumes_retry_names_the_path() {
            let (s, store, k, _, e) = refused_after_the_warning(true);
            let mut store = store
                .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e + 1))
                .with_lbp_refusal(LbpRefusalAt::deferred(k + 1, 0, k + 1));
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("one refusal in the re-send is retried");
            };
            let err = match ready.seal_with_retry(&s.conn, &mut store) {
                Err(e) => e,
                Ok(_) => panic!("the seal's refusal after the retry must not seal"),
            };
            assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("second write the drive refused"), "{msg}");
            assert!(msg.contains("host-to-drive path"), "{msg}");
        }

        /// #531, item 174's applied reading: the resumed run has its own one
        /// retry. A refusal in its re-send is retried from the file the
        /// drive's position is in, and the tape seals; a second leaves the
        /// session resumable with no seal on the tape (invariant 1), naming
        /// the host-to-drive path.
        #[test]
        fn a_refusal_in_the_resumes_resend_is_retried_once() {
            // One refusal: retried, then sealed.
            let (s, store, k, _, e) = refused_after_the_warning(true);
            let mut store = store.with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e + 1));
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("one refusal in the re-send is retried");
            };
            assert_eq!(ready.ending(), Ending::Short { ended_after: k });
            let pending = ready.seal_with_retry(&s.conn, &mut store).unwrap();
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::write_confirm(false))
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Short { ended_after: k });

            // Two: the second is an error, and nothing seals.
            let (s, store, _, _, e) = refused_after_the_warning(true);
            let mut store = store
                .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e + 1))
                .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e + 1));
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let err = match interrupted.resume_checking(
                &s.conn,
                &s.keys,
                SliceCheck::Size,
                &mut store,
                || false,
            ) {
                Err(e) => e,
                Ok(_) => panic!("a second refusal in the resumed run must not reach a seal"),
            };
            let msg = err.to_string();
            assert!(msg.contains("second write the drive refused"), "{msg}");
            assert!(msg.contains("host-to-drive path"), "{msg}");
            assert_eq!(
                store.syncs.iter().filter(|s| **s).count(),
                0,
                "no seal on the tape"
            );
            assert!(
                position_statuses(&s)
                    .iter()
                    .any(|(p, st)| *p == e && st == "pending"),
                "the file the drive refused stays owed: {:?}",
                position_statuses(&s)
            );
        }

        /// What a hash mismatch in item 174's re-send says and leaves (W3,
        /// ADR-0012 item 347 Q18), on either route into the re-send: that it
        /// was the re-send, the hashes, the slice named (number, unit,
        /// version, staged path) with the remedy, the mark beside the staged
        /// file, and that file still owed. And what comes next (item 347
        /// Q14, review round 1; item 349 Q38; item 350 Q44): `volume resume`
        /// refuses the marked slice, no sealed copy holds it here to read
        /// back, and a slice staged again cannot match the hash the session
        /// recorded; the text names `volume abort`, then the remedy, then
        /// `volume write`, never the resume, and still as the interrupted
        /// write it always was. `err`
        /// is the error as the operator's command has it (`in_write_session`
        /// applied, as `volume_write` and the resume do).
        fn assert_resend_mismatch_named(s: &Short, err: TapectlError, slice: &BuildSlice, at: u32) {
            let label = s.built.layout.label.clone();
            assert_eq!(
                err.write_outcome(),
                Some(crate::error::WriteOutcome::Interrupted),
                "{err}"
            );
            let msg = err.to_string();
            let rendered = crate::error::render(&anyhow::Error::from(err), Some(&s.conn));
            for text in [&msg, &rendered] {
                assert!(
                    !text.contains("tapectl volume resume"),
                    "a resume would stream the marked slice again: {text}"
                );
                assert!(
                    !text.contains("a write refuses it before the tape moves until it matches"),
                    "the very next command is not that write: {text}"
                );
                let abort = text
                    .find(&format!("`tapectl volume abort {label}`"))
                    .unwrap_or_else(|| panic!("names the abort: {text}"));
                let remedy = text
                    .find("tapectl stage clean --unit a --version 1 --force")
                    .unwrap_or_else(|| panic!("names the remedy: {text}"));
                let write = text
                    .find(&format!("`tapectl volume write {label}`"))
                    .unwrap_or_else(|| panic!("names the write: {text}"));
                assert!(abort < remedy && remedy < write, "in that order: {text}");
                assert!(
                    text.contains("`volume resume` refuses to send the slice while it is marked")
                        && text.contains("no sealed copy holds it to read back")
                        && text.contains("cannot match the hash the session already recorded"),
                    "says why not resume: {text}"
                );
            }
            assert!(
                msg.contains("re-send after a refusal under Logical Block Protection"),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("hash mismatch at position {at}")),
                "{msg}"
            );
            let named = format!(
                "slice {} of \"a\" v1, staged at {}",
                slice.slice_number,
                slice.staging_path.display()
            );
            assert!(msg.contains(&named), "{named}: {msg}");
            assert!(
                msg.contains("tapectl stage clean --unit a --version 1 --force"),
                "the remedy: {msg}"
            );
            let marker = crate::staging::hash_mismatch_marker(&slice.staging_path);
            assert!(msg.contains(&marker.display().to_string()), "{msg}");
            assert!(marker.exists(), "the mismatch is recorded beside the slice");
            assert!(
                position_statuses(s)
                    .iter()
                    .any(|(p, st)| *p == at && st == "pending"),
                "the mismatched file stays owed: {:?}",
                position_statuses(s)
            );
        }

        /// A sealed volume `copy` whose completed write of `unit`'s stage
        /// set holds `slice`'s row at tape file 4: a copy `volume read-slices
        /// --from` brings that very row back from (ADR-0012 item 350 Q44).
        fn copy_holding(s: &Short, unit: &BuildUnit, slice: &BuildSlice, copy: &str) {
            s.conn
                .execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status, sealed_at)
                     VALUES (?1, 'lto', 'lto8', 'LTO-6', 2500000000000, 'sealed',
                             datetime('now'))",
                    [copy],
                )
                .unwrap();
            let volume_id = s.conn.last_insert_rowid();
            s.conn
                .execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![unit.stage_set_id, unit.snapshot_id, volume_id],
                )
                .unwrap();
            let write_id = s.conn.last_insert_rowid();
            s.conn
                .execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                                  sha256_on_volume)
                     VALUES (?1, ?2, '4', 'written', ?3)",
                    params![write_id, slice.slice_id, slice.sha256_encrypted],
                )
                .unwrap();
        }

        /// Item 350 (Q44): the re-send's mismatch of a slice a sealed copy
        /// holds says what the resume's refusal says on its read-back
        /// route: `volume read-slices --from` the copy, then `volume
        /// resume`, which continues the session; no abort, no fresh write.
        /// The slice is still named and marked, and stays owed.
        #[test]
        fn a_hash_mismatch_in_the_resend_of_a_slice_a_copy_holds_names_read_back_then_resume() {
            let (s, mut store, _, _, e) = refused_after_the_warning(false);
            let slice = &s.units[0].slices[1];
            copy_holding(&s, &s.units[0], slice, "COPY-1");
            rot_in_place(&slice.staging_path);
            let label = s.built.layout.label.clone();
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let err = match interrupted.resume_checking(
                &s.conn,
                &s.keys,
                SliceCheck::Size,
                &mut store,
                || false,
            ) {
                Err(e) => e,
                Ok(_) => panic!("the rotted slice must stop the resume's re-send"),
            };
            assert_eq!(
                err.write_outcome(),
                Some(crate::error::WriteOutcome::Interrupted),
                "{err}"
            );
            let msg = err.to_string();
            let rendered = crate::error::render(&anyhow::Error::from(err), Some(&s.conn));
            for text in [&msg, &rendered] {
                let read_back = text
                    .find("`tapectl volume read-slices a --from COPY-1 --version 1`")
                    .unwrap_or_else(|| panic!("names the read-back: {text}"));
                let resume = text
                    .find(&format!("`tapectl volume resume {label}`"))
                    .unwrap_or_else(|| panic!("names the resume: {text}"));
                assert!(read_back < resume, "in that order: {text}");
                assert_eq!(
                    text.matches("tapectl volume resume").count(),
                    1,
                    "one resume: {text}"
                );
                for not in [
                    "tapectl volume abort",
                    "tapectl volume write",
                    "stage clean",
                ] {
                    assert!(!text.contains(not), "{not}: {text}");
                }
            }
            let marker = crate::staging::hash_mismatch_marker(&slice.staging_path);
            assert!(msg.contains(&marker.display().to_string()), "{msg}");
            assert!(marker.exists());
            assert!(
                position_statuses(&s)
                    .iter()
                    .any(|(p, st)| *p == e && st == "pending"),
                "the mismatched file stays owed: {:?}",
                position_statuses(&s)
            );
        }

        /// Item 350 (Q14 under Q44, the nits on `mismatch_head`): the
        /// remedy a mismatch gives is worked out from the verdict the send
        /// already holds, so it does not hash the slice again. The case
        /// that showed it: a slice whose stream did not match although the
        /// file hashes right now (a fault on the way), of a set a range
        /// holds. Before, the remedy's own check of the mark hashed the file,
        /// found it whole, removed the mark and counted the slice as not
        /// missing: the text said "It is marked (…)" of a mark that was gone,
        /// and named re-staging, not the range holder. Now the mark stays,
        /// as the text says, and the remedy reads it back from the holder.
        #[test]
        fn a_mismatch_text_names_a_mark_that_is_there_and_the_range_holder() {
            let s = short_fixture(&[("a", &[SLICE])]);
            let (unit, slice) = (&s.units[0], &s.units[0].slices[0]);
            s.conn
                .execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status, sealed_at)
                     VALUES ('RANGE-1', 'lto', 'lto8', 'LTO-6', 2500000000000, 'sealed',
                             datetime('now'))",
                    [],
                )
                .unwrap();
            let volume_id = s.conn.last_insert_rowid();
            s.conn
                .execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'range')",
                    params![unit.stage_set_id, unit.snapshot_id, volume_id],
                )
                .unwrap();
            let write_id = s.conn.last_insert_rowid();
            s.conn
                .execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                     VALUES (?1, ?2, '8', 'written')",
                    params![write_id, slice.slice_id],
                )
                .unwrap();
            let entry = s
                .built
                .layout
                .entries
                .iter()
                .find(|e| {
                    e.kind
                        == ZoneKind::Slice {
                            stage_slice_id: slice.slice_id,
                        }
                })
                .unwrap();
            let text = hash_mismatch_reason(
                &s.conn,
                "SHORT01",
                entry,
                &slice.staging_path,
                Some(&slice.sha256_encrypted),
                "0000",
            );
            let marker = crate::staging::hash_mismatch_marker(&slice.staging_path);
            assert!(
                text.contains(&format!("It is marked ({})", marker.display())),
                "{text}"
            );
            assert!(marker.exists(), "the mark the text names is there: {text}");
            assert!(
                text.contains("tapectl volume read-slices a --from RANGE-1 --version 1"),
                "{text}"
            );
        }

        /// ADR-0012 item 352 (Q52): `volume resume` judges only the slices it
        /// still sends. A marked slice the session already wrote (another
        /// volume's write marked the shared file) is no reason to refuse; a
        /// marked slice at or after the resume point still is, and its text
        /// does not say the resume would send a written slice again.
        #[test]
        fn the_resume_refusal_judges_only_slices_from_its_cursor_on() {
            let (s, _store, _, e0, e) = refused_after_the_warning(false);
            assert!(
                e0 < e,
                "premise: a's first slice is written, its second owed"
            );
            let (written, owed) = (&s.units[0].slices[0], &s.units[0].slices[1]);
            let refusal = |s: &Short| -> Option<String> {
                InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap()
                    .marked_slice_refusal(&s.conn)
                    .unwrap()
                    .map(|e| e.to_string())
            };
            rot_in_place(&written.staging_path);
            crate::staging::mark_hash_mismatch(&written.staging_path, "another write").unwrap();
            assert_eq!(
                refusal(&s),
                None,
                "a marked slice already written is no reason to refuse"
            );

            // Positive control: a marked slice at the cursor still refuses,
            // and only it is named.
            rot_in_place(&owed.staging_path);
            crate::staging::mark_hash_mismatch(&owed.staging_path, "a test").unwrap();
            let text = refusal(&s).expect("a marked slice still to be sent refuses");
            assert_eq!(text.matches("\n    - slice ").count(), 1, "{text}");
            assert!(
                !text.contains("send the same file again"),
                "no written slice is sent again: {text}"
            );
        }

        /// ADR-0012 item 352 (Q52), the recorded early warning: a resume past
        /// a recorded warning (K) seals and sends nothing beyond K, so a slice
        /// after K that another copy's write marked is no reason to refuse.
        /// Positive control: one at or before K, still owed, refuses.
        #[test]
        fn the_resume_refusal_ignores_marked_slices_after_a_recorded_warning() {
            let (s, _store, k, _e0, e) = refused_after_the_warning(false);
            let refusal = |s: &Short| -> Option<String> {
                InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap()
                    .marked_slice_refusal(&s.conn)
                    .unwrap()
                    .map(|e| e.to_string())
            };
            let after = &s.units[2].slices[0];
            assert!(slice_at(&s, 2, 0) > k, "premise: c's slice is after K");
            rot_in_place(&after.staging_path);
            crate::staging::mark_hash_mismatch(&after.staging_path, "another copy").unwrap();
            assert_eq!(
                refusal(&s),
                None,
                "the resume seals at K+1 and never sends a slice after K"
            );

            // Positive control: the owed slice at or before K still refuses.
            let owed = &s.units[0].slices[1];
            assert_eq!(slice_at(&s, 0, 1), e, "premise: e is a's second slice");
            rot_in_place(&owed.staging_path);
            crate::staging::mark_hash_mismatch(&owed.staging_path, "a test").unwrap();
            let text = refusal(&s).expect("a marked slice the resume re-sends refuses");
            assert_eq!(text.matches("\n    - slice ").count(), 1, "{text}");
        }

        /// ADR-0012 item 352 (Q52): after the `read-slices --from` remedy
        /// repoints every slice of the unit, `volume resume` says "tape file N
        /// is sent from ..." only for the slices it still sends, not one line
        /// per slice already written. Positive control: the owed slice's line.
        #[test]
        fn the_resume_announces_a_read_back_path_only_for_slices_it_sends() {
            let (s, _store, _, e0, e) = refused_after_the_warning(false);
            let dir = tempfile::tempdir().unwrap();
            for (n, slice) in s.units[0].slices.iter().enumerate() {
                let clone = dir.path().join(format!("slice_{n}.dat"));
                std::fs::copy(&slice.staging_path, &clone).unwrap();
                s.conn
                    .execute(
                        "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                        params![clone.to_str().unwrap(), slice.slice_id],
                    )
                    .unwrap();
            }
            let mut interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ((), heard) = crate::progress::heard::during(|| {
                interrupted.follow_read_back(&s.conn).unwrap();
            });
            assert_eq!(
                heard.count(&format!("tape file {e} is sent from")).0,
                1,
                "the owed slice is announced"
            );
            assert_eq!(
                heard.count(&format!("tape file {e0} is sent from")).0,
                0,
                "a slice already written is not: {:?}",
                heard.stderr
            );
        }

        /// ADR-0012 item 354 (Q63, W2): the announcement follows the same
        /// predicate the marked-slice refusal does. With a warning recorded
        /// and a refusal after it, only positions from the first pending one
        /// through K are sent: a repointed slice after K is not announced.
        /// With no refusal after the warning the resume sends nothing, so no
        /// line at all. Positive control: the owed slice's line.
        #[test]
        fn the_resume_announces_nothing_past_a_recorded_warning() {
            let (s, _store, k, _e0, e) = refused_after_the_warning(false);
            let dir = tempfile::tempdir().unwrap();
            let after = &s.units[2].slices[0];
            assert!(slice_at(&s, 2, 0) > k, "premise: c's slice is after K");
            for (n, slice) in s.units[0].slices.iter().chain([after]).enumerate() {
                let clone = dir.path().join(format!("slice_{n}.dat"));
                std::fs::copy(&slice.staging_path, &clone).unwrap();
                s.conn
                    .execute(
                        "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                        params![clone.to_str().unwrap(), slice.slice_id],
                    )
                    .unwrap();
            }
            let heard_for = |refusal_after_warning: bool| {
                let mut interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap();
                interrupted.recorded.refusal_after_warning = refusal_after_warning;
                let ((), heard) = crate::progress::heard::during(|| {
                    interrupted.follow_read_back(&s.conn).unwrap();
                });
                heard
            };
            let heard = heard_for(true);
            assert_eq!(
                heard.count(&format!("tape file {e} is sent from")).0,
                1,
                "positive control: the owed slice is announced: {:?}",
                heard.stderr
            );
            assert_eq!(
                heard
                    .count(&format!("tape file {} is sent from", slice_at(&s, 2, 0)))
                    .0,
                0,
                "a slice after K is never sent: {:?}",
                heard.stderr
            );
            let heard = heard_for(false);
            assert_eq!(
                heard.count("is sent from").0,
                0,
                "no refusal after the warning: the resume sends nothing: {:?}",
                heard.stderr
            );
        }

        /// ADR-0012 item 354 (Q63, W2's wrong_size remark): the size refusal
        /// judges only what the resume sends, by the same predicate. A
        /// repointed slice the session already wrote, replaced by a file of
        /// another size, is no reason to refuse; the owed one still is.
        #[test]
        fn the_resume_size_refusal_judges_only_slices_it_sends() {
            let (s, _store, _, e0, e) = refused_after_the_warning(false);
            let dir = tempfile::tempdir().unwrap();
            for (n, slice) in s.units[0].slices.iter().enumerate() {
                let clone = dir.path().join(format!("slice_{n}.dat"));
                std::fs::copy(&slice.staging_path, &clone).unwrap();
                s.conn
                    .execute(
                        "UPDATE stage_slices SET staging_path = ?1 WHERE id = ?2",
                        params![clone.to_str().unwrap(), slice.slice_id],
                    )
                    .unwrap();
            }
            assert!(e0 < e);
            // The written slice's read-back is the wrong size.
            std::fs::write(dir.path().join("slice_0.dat"), b"short").unwrap();
            let mut interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            interrupted
                .follow_read_back(&s.conn)
                .expect("a written slice's wrong-size copy is no reason to refuse");
            // Positive control: the owed slice's read-back of another size refuses.
            std::fs::write(dir.path().join("slice_1.dat"), b"short").unwrap();
            let mut interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let err = interrupted
                .follow_read_back(&s.conn)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not the size the session recorded"), "{err}");
            assert_eq!(err.matches("\n  - slice ").count(), 1, "{err}");
        }

        /// Item 350 (Q44): the resume's refusal of marked slices takes the
        /// read-back route only when a sealed copy holds every one of them.
        /// Unit a's slice has a copy and unit b's has none: the session
        /// cannot be continued, so the remedy is the abort, each replaced
        /// (a read back, b staged again), then the write. With a copy of
        /// b's too: read each back, then `volume resume`, and no abort.
        #[test]
        fn the_resume_refusal_reads_back_only_when_a_copy_holds_every_marked_slice() {
            let (s, _store, _, _, _) = refused_after_the_warning(false);
            let label = s.built.layout.label.clone();
            let (a, b) = (&s.units[0], &s.units[1]);
            // Item 352 (Q52): a's first slice is written; the owed one is its second.
            for slice in [&a.slices[1], &b.slices[0]] {
                rot_in_place(&slice.staging_path);
                crate::staging::mark_hash_mismatch(&slice.staging_path, "a test").unwrap();
            }
            copy_holding(&s, a, &a.slices[1], "COPY-A");
            let refusal = |s: &Short| -> String {
                InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap()
                    .marked_slice_refusal(&s.conn)
                    .unwrap()
                    .expect("the marked slices refuse the resume")
                    .to_string()
            };
            let at = |text: &str, what: &str| {
                text.find(what)
                    .unwrap_or_else(|| panic!("names {what}: {text}"))
            };

            let mixed = refusal(&s);
            let abort = at(&mixed, &format!("`tapectl volume abort {label}`"));
            let a_back = at(
                &mixed,
                "tapectl volume read-slices a --from COPY-A --version 1",
            );
            let b_again = at(&mixed, "tapectl stage clean --unit b --version 1 --force");
            let write = at(&mixed, &format!("`tapectl volume write {label}`"));
            assert!(
                abort < a_back && a_back < b_again && b_again < write,
                "{mixed}"
            );
            assert!(!mixed.contains("tapectl volume resume"), "{mixed}");

            copy_holding(&s, b, &b.slices[0], "COPY-B");
            let both = refusal(&s);
            let a_back = at(
                &both,
                "tapectl volume read-slices a --from COPY-A --version 1",
            );
            let b_back = at(
                &both,
                "tapectl volume read-slices b --from COPY-B --version 1",
            );
            let resume = at(&both, &format!("`tapectl volume resume {label}`"));
            assert!(a_back < b_back && b_back < resume, "{both}");
            for not in [
                "tapectl volume abort",
                "tapectl volume write",
                "stage clean",
            ] {
                assert!(!both.contains(not), "{not}: {both}");
            }
        }

        /// W3 on the resume's re-send (#531): a slice that rotted between
        /// the runs is named and marked, as the first send's L2 abort does.
        /// Before, the error was the bare hashes.
        #[test]
        fn a_hash_mismatch_in_the_resumes_resend_names_its_slice_and_marks_it() {
            let (s, mut store, _, _, e) = refused_after_the_warning(false);
            let slice = &s.units[0].slices[1];
            assert_eq!(slice_at(&s, 0, 1), e, "premise: e is a's second slice");
            rot_in_place(&slice.staging_path);
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let err = match interrupted.resume_checking(
                &s.conn,
                &s.keys,
                SliceCheck::Size,
                &mut store,
                || false,
            ) {
                Err(e) => e,
                Ok(_) => panic!("the rotted slice must stop the resume's re-send"),
            };
            assert_resend_mismatch_named(&s, err, slice, e);
        }

        /// W3 on the re-send before a retried seal (item 174): the slice the
        /// re-send returns to has rotted since its first send, and it is
        /// named and marked. Before, the error was the bare hashes.
        #[test]
        fn a_hash_mismatch_in_the_seals_resend_names_its_slice_and_marks_it() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let e0 = slice_at(&s, 0, 0);
            let mut store = warning_in(&s, k).with_protection(Protection::Lbp { reads: true });
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            let mut store = store.with_lbp_refusal(LbpRefusalAt::deferred(e0, 0, k + 1));
            let slice = &s.units[0].slices[0];
            rot_in_place(&slice.staging_path);
            // As `volume_write` has it (write.rs: `e.in_write_session(label)`).
            let label = s.built.layout.label.clone();
            let err = match ready.seal_with_retry(&s.conn, &mut store) {
                Err(e) => e.in_write_session(&label),
                Ok(_) => panic!("the rotted slice must stop the re-send before the seal"),
            };
            assert_eq!(
                store.syncs.iter().filter(|s| **s).count(),
                0,
                "no seal on the tape"
            );
            assert_resend_mismatch_named(&s, err, slice, e0);
        }

        /// #531: a refusal at the seal when the run's one retry is already
        /// spent (here by the resume's re-send) is not retried, but the file
        /// the drive's position is in goes back to `pending` with every later
        /// one, as in every other refusal exit; so the next resume re-sends
        /// it and seals where the warning decided. Before, every position
        /// stayed `written`, and that resume sealed from the medium alone.
        #[test]
        fn a_refusal_at_the_seal_after_the_runs_retry_leaves_its_file_owed() {
            for torn in [true, false] {
                let (s, store, k, _, e) = refused_after_the_warning(torn);
                let mut store = store
                    .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, e + 1))
                    .with_lbp_refusal(LbpRefusalAt::deferred(e, 0, k + 1));
                let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap();
                let ResumeOutcome::Ready(ready) = interrupted
                    .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                    .unwrap()
                else {
                    panic!("torn={torn}: one refusal in the re-send is retried");
                };
                let err = match ready.seal_with_retry(&s.conn, &mut store) {
                    Err(e) => e,
                    Ok(_) => panic!("torn={torn}: the retry is spent; the seal's refusal stops"),
                };
                assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
                assert!(
                    position_statuses(&s)
                        .iter()
                        .all(|(p, st)| (*p < e) == (st == "written")),
                    "torn={torn}: e and every later position pending: {:?}",
                    position_statuses(&s)
                );

                s.conn
                    .execute(
                        "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                        params![s.volume_id],
                    )
                    .unwrap();
                if torn {
                    store.files.push(vec![0x5a; SBS as usize]);
                    store.syncs.push(false);
                }
                let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                    .unwrap()
                    .unwrap();
                let ResumeOutcome::Ready(ready) = interrupted
                    .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                    .unwrap()
                else {
                    panic!("torn={torn}: the next resume re-sends and is ready to seal");
                };
                assert_eq!(ready.ending(), Ending::Short { ended_after: k });
                let pending = ready.seal_with_retry(&s.conn, &mut store).unwrap();
                let done = sealed(
                    pending
                        .confirm(&s.conn, &mut store, Tier::write_confirm(false))
                        .unwrap(),
                );
                assert_eq!(done.ending, Ending::Short { ended_after: k }, "torn={torn}");
            }
        }

        /// #531: the resumed run's re-send starts at e, so its one retry
        /// reaches a refusal the seal's write surfaces for a block of e
        /// (`run_first_position` is where the run began writing, not the
        /// seal), and the tape seals.
        #[test]
        fn a_resumed_run_keeps_its_one_retry_for_the_seal() {
            let (s, store, k, _, e) = refused_after_the_warning(false);
            let mut store = store.with_lbp_refusal(LbpRefusalAt::deferred(e, 0, k + 1));
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("the resume re-sends and is ready to seal");
            };
            let pending = ready.seal_with_retry(&s.conn, &mut store).unwrap();
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::write_confirm(false))
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Short { ended_after: k });
            assert_eq!(confirm_tiers(&s), ["full"]);
        }

        /// #531: st and the drive write behind, so the refusal that stops a
        /// re-send can be of a block of a file the re-send already wrote and
        /// recorded `written` (here `a`'s first slice, e0, surfacing in the
        /// write of e). That file is not whole either: it goes back to
        /// `pending` with every later one, so a resume writes it again even
        /// when the device's close left a torn copy of it counted on the
        /// medium. Before, it stayed `written` and the resume began after it.
        #[test]
        fn a_refusal_of_an_earlier_resent_file_sends_it_back_to_pending() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let (e0, e) = (slice_at(&s, 0, 0), slice_at(&s, 0, 1));
            let mut store = warning_in(&s, k).with_protection(Protection::Lbp { reads: true });
            let (s, outcome) = execute(s, &mut store);
            let ready = ready(outcome);
            let mut store = store
                .with_lbp_refusal(LbpRefusalAt::deferred(e0, 0, k + 1))
                .with_lbp_refusal(LbpRefusalAt::deferred(e0, 1, e));
            assert!(ready.seal_with_retry(&s.conn, &mut store).is_err());
            assert_eq!(
                position_statuses(&s)
                    .into_iter()
                    .filter(|(p, _)| *p >= e0)
                    .map(|(_, st)| st)
                    .collect::<Vec<_>>(),
                ["pending"; 5],
                "e0, whose block the drive refused, and every later position"
            );

            // The close's filemark counted what the drive kept of e0.
            store.files.push(vec![0x5a; SBS as usize]);
            store.syncs.push(false);
            s.conn
                .execute(
                    "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                    params![s.volume_id],
                )
                .unwrap();
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("the resume re-sends and is ready to seal");
            };
            let pending = ready.seal_with_retry(&s.conn, &mut store).unwrap();
            let done = sealed(
                pending
                    .confirm(&s.conn, &mut store, Tier::write_confirm(false))
                    .unwrap(),
            );
            assert_eq!(done.ending, Ending::Short { ended_after: k });
        }

        /// #531's gate: without a refusal after the warning, the resume
        /// still writes no data entry (`layout-session.md`, "Resume after a
        /// crash past the warning", step 3). A `pending` position at or
        /// before K left by the medium's own loss (#403) seals at the
        /// medium, as before.
        #[test]
        fn without_a_refusal_after_the_warning_the_resume_writes_no_data_entry() {
            let s = three_units();
            let k = slice_at(&s, 1, 0);
            let mut store = warning_in(&s, k);
            let (s, outcome) = execute(s, &mut store);
            let _ = ready(outcome);
            s.conn
                .execute(
                    "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                    params![s.volume_id],
                )
                .unwrap();
            // The medium lost file K; a position before it is owed too.
            store.files.truncate(k as usize);
            store.syncs.truncate(k as usize);
            s.conn
                .execute(
                    "UPDATE write_positions SET status = 'pending'
                     WHERE CAST(position AS INTEGER) >= ?1",
                    params![k - 1],
                )
                .unwrap();
            let interrupted = InterruptedSession::rehydrate(&s.conn, s.volume_id)
                .unwrap()
                .unwrap();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&s.conn, &s.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("the resume seals at the medium");
            };
            assert_eq!(ready.ending(), Ending::Short { ended_after: k - 1 });
            assert_eq!(store.files.len() as u32, k, "no data entry written");
        }
    }

    /// #388: Logical Block Protection in the write session — item 174's
    /// retry, migration 041's record and item 175's read check.
    mod lbp {
        use super::*;
        use crate::store::{LbpRefusalAt, Protection};

        fn lbp_store() -> MemStore {
            MemStore::new(BS as usize).with_protection(Protection::Lbp { reads: true })
        }

        /// The fixture's session planned over `store` and executed.
        fn execute(f: Fixture, store: &mut MemStore) -> (ExecuteOutcome, Fixture2) {
            let Fixture {
                conn,
                built,
                keys,
                units,
                volume_id,
                inputs: _,
                _slices_dir,
                _session_dir,
            } = f;
            let planned = built
                .into_validated(&keys, SliceCheck::Size, store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap();
            let outcome = planned.execute_checking(&conn, store, || false).unwrap();
            (
                outcome,
                Fixture2 {
                    conn,
                    keys,
                    volume_id,
                    _slices_dir,
                    _session_dir,
                },
            )
        }

        /// What a test still needs once the session owns the Layout.
        struct Fixture2 {
            conn: Connection,
            keys: KeyAvailability,
            volume_id: i64,
            _slices_dir: TempDir,
            _session_dir: TempDir,
        }

        fn ready(outcome: ExecuteOutcome) -> ReadyToSeal {
            match outcome {
                ExecuteOutcome::Ready(r) => r,
                ExecuteOutcome::Interrupted(i) => {
                    panic!("expected Ready, got Interrupted: {:?}", i.reason())
                }
                ExecuteOutcome::Aborted(a) => panic!("expected Ready, got Aborted: {}", a.reason),
            }
        }

        fn assert_sealed(f: &Fixture2, sealed: SealedPending, store: &mut MemStore) {
            match sealed.confirm(&f.conn, store, Tier::Integrity).unwrap() {
                ConfirmOutcome::Sealed(_) => {}
                ConfirmOutcome::Quarantined(q) => panic!("quarantined: {:?}", q.reason),
                ConfirmOutcome::Inconclusive(i) => {
                    panic!("inconclusive: {:?}", i.evidence.mismatches)
                }
            }
            let written: i64 = f
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM write_positions WHERE status = 'written'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(written, 2, "both slices written");
        }

        /// The `write_lbp_retry` events: the file each retry returned to.
        fn retries(conn: &Connection) -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT new_value FROM events WHERE action = 'write_lbp_retry' ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        }

        fn write_lbp(conn: &Connection, volume_id: i64) -> (Option<String>, Option<String>) {
            conn.query_row(
                "SELECT write_lbp, write_lbp_note FROM volumes WHERE id = ?1",
                params![volume_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        }

        fn slice_statuses(conn: &Connection) -> Vec<String> {
            let mut stmt = conn
                .prepare("SELECT status FROM write_positions ORDER BY CAST(position AS INTEGER)")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        }

        /// The fixture's files in position order: id_thunk 0 … front index 3
        /// … slice_1 8, slice_2 9; the seal 10.
        const SLICE_1: u32 = 8;
        const SLICE_2: u32 = 9;
        const SEAL: u32 = 10;

        /// Item 174 in the file being sent: the drive's position is in that
        /// file, the session returns to its planned start, writes it again
        /// and seals; the front index — every planned position — is the one
        /// it planned, and the confirm's chain walk holds the tape to it.
        #[test]
        fn a_refusal_is_retried_from_the_start_of_its_file_and_the_session_seals() {
            let f = make_fixture();
            let front_index: Vec<u8> = {
                let e = &f.built.layout.entries[3];
                assert!(matches!(e.kind, ZoneKind::FrontIndex), "positive control");
                let mut bytes = std::fs::read(entry_path(e).unwrap()).unwrap();
                bytes.resize(bytes.len().div_ceil(BS as usize) * BS as usize, 0);
                bytes
            };
            let mut store =
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let ready = ready(outcome);
            assert_eq!(retries(&f.conn), ["9"]);
            assert_eq!(store.files.len(), 10, "every content file, once each");
            assert_eq!(store.files[3], front_index, "the front index as planned");
            let sealed = ready.seal_with_retry(&f.conn, &mut store).unwrap();
            assert_sealed(&f, sealed, &mut store);
            assert_eq!(write_lbp(&f.conn, f.volume_id), (Some("on".into()), None));
        }

        /// #388: item 174's retry tells the operator once on stderr and once
        /// in the session log, counted over the run as `main` sets it up
        /// (`progress::heard`). It was one print and two log lines: a WARN
        /// event, which main's file layer tees, beside its own log line.
        #[test]
        fn the_retry_is_one_print_and_one_log_line() {
            let f = make_fixture();
            let mut store =
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2));
            let ((outcome, f), heard) = crate::progress::heard::during(|| execute(f, &mut store));
            let _ready = ready(outcome);
            assert_eq!(retries(&f.conn), ["9"], "positive control: one retry");
            assert_eq!(
                heard.count("writing on again from the start of tape file 9, once"),
                (1, 1),
                "{:?}",
                heard.log
            );
        }

        /// st and the drive write behind: the refusal of a block of slice_1
        /// comes back on slice_2's write, and the drive's position sends the
        /// retry back to slice_1, the earlier file. mhvtl's way (the block
        /// stored, the position one past it) lands in the same file.
        #[test]
        fn a_refusal_deferred_to_a_later_file_returns_to_the_file_it_was_in() {
            for at in [
                LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2),
                LbpRefusalAt {
                    stored_before_refusing: true,
                    ..LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1)
                },
                LbpRefusalAt::deferred(3, 0, SLICE_2),
            ] {
                let f = make_fixture();
                let mut store = lbp_store().with_lbp_refusal(at);
                let (outcome, f) = execute(f, &mut store);
                let ready = ready(outcome);
                assert_eq!(retries(&f.conn), [at.file.to_string()], "{at:?}");
                let sealed = ready.seal_with_retry(&f.conn, &mut store).unwrap();
                assert_sealed(&f, sealed, &mut store);
            }
        }

        /// A refusal st and the drive deferred to the seal's synchronous
        /// filemark — a block of slice_2, or of the seal itself: the session
        /// returns to the file it was in, writes on from staging, and seals.
        #[test]
        fn a_refusal_at_the_seal_rewrites_from_the_file_it_was_in() {
            for (at, from) in [
                (LbpRefusalAt::deferred(SLICE_2, 0, SEAL), "9"),
                (LbpRefusalAt::deferred(SEAL, 0, SEAL), "10"),
            ] {
                let f = make_fixture();
                let mut store = lbp_store().with_lbp_refusal(at);
                let (outcome, f) = execute(f, &mut store);
                let ready = ready(outcome);
                assert!(
                    retries(&f.conn).is_empty(),
                    "nothing refused before the seal"
                );
                let sealed = ready.seal_with_retry(&f.conn, &mut store).unwrap();
                assert_eq!(retries(&f.conn), [from]);
                assert_eq!(store.files.len(), 11);
                assert_eq!(store.syncs.iter().filter(|s| **s).count(), 1, "one seal");
                assert_sealed(&f, sealed, &mut store);
            }
        }

        /// One retry per run: a second refusal leaves the session
        /// `interrupted` (#408), naming the host-to-drive path. Its block is
        /// in slice_1 again, deferred to slice_2's write, so slice_1 goes
        /// back to `pending` too; `volume resume` then writes both and seals.
        #[test]
        fn a_second_refusal_leaves_the_session_interrupted_and_resume_completes_it() {
            let f = make_fixture();
            let mut store = lbp_store()
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1))
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let interrupted = match outcome {
                ExecuteOutcome::Interrupted(i) => i,
                ExecuteOutcome::Ready(_) => panic!("expected Interrupted, got Ready"),
                ExecuteOutcome::Aborted(a) => panic!("never aborted for this cause: {}", a.reason),
            };
            let reason = interrupted.reason().unwrap().to_string();
            assert!(
                reason.contains("second write the drive refused"),
                "{reason}"
            );
            assert!(reason.contains("host-to-drive path"), "{reason}");
            assert_eq!(
                retries(&f.conn),
                ["8"],
                "the first was retried, the second not"
            );
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["interrupted"]);
            assert_eq!(slice_statuses(&f.conn), ["pending", "pending"]);

            let ready = match interrupted
                .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            {
                ResumeOutcome::Ready(r) => r,
                _ => panic!("expected Ready after the resume"),
            };
            let sealed = ready.seal_with_retry(&f.conn, &mut store).unwrap();
            assert_sealed(&f, sealed, &mut store);
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["completed"]);
            assert_eq!(write_lbp(&f.conn, f.volume_id), (Some("on".into()), None));
        }

        /// The coordinator's 388b addition 2: `TAPECTL_TEST_LBP_CORRUPT_BLOCK`
        /// takes a list, counted from 1 since the open with every re-sent
        /// block counted too (`lbp::CorruptBlocks`, which the test double
        /// shares with `TapeDevice`). One number, slice_2's first block, is
        /// refused and retried, and the session seals. Two, the second the
        /// retry's first block (slice_2 sent again), are the second refusal:
        /// the session is left `interrupted` after one retry.
        #[test]
        fn two_corrupt_blocks_retry_once_then_leave_the_session_interrupted() {
            let blocks_before = |f: &Fixture, file: u32| -> u64 {
                f.built.layout.entries[..file as usize]
                    .iter()
                    .map(|e| e.on_tape_bytes(BS).unwrap() / BS)
                    .sum()
            };

            let f = make_fixture();
            let first = blocks_before(&f, SLICE_2) + 1;
            let mut store = lbp_store().with_lbp_corrupt_blocks(&[first]);
            let (outcome, f) = execute(f, &mut store);
            let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
            assert_eq!(retries(&f.conn), ["9"], "one number: refused, retried");
            assert_sealed(&f, sealed, &mut store);

            let f = make_fixture();
            let first = blocks_before(&f, SLICE_2) + 1;
            let mut store = lbp_store().with_lbp_corrupt_blocks(&[first, first + 1]);
            let (outcome, f) = execute(f, &mut store);
            let interrupted = match outcome {
                ExecuteOutcome::Interrupted(i) => i,
                ExecuteOutcome::Ready(_) => panic!("expected Interrupted, got Ready"),
                ExecuteOutcome::Aborted(a) => panic!("never aborted for this cause: {}", a.reason),
            };
            let reason = interrupted.reason().unwrap().to_string();
            assert!(
                reason.contains("second write the drive refused"),
                "{reason}"
            );
            assert_eq!(
                retries(&f.conn),
                ["9"],
                "the first was retried, the second not"
            );
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["interrupted"]);
        }

        /// Block n of file k, n > 0: the fixture built at a 4 KiB block, so
        /// RESTORE.sh (file 2) is many blocks. A refusal of its fourth block,
        /// deferred by write-behind to file 4's write, sends the retry back to
        /// file 2's planned start, the HP's way and mhvtl's; the session seals
        /// and the confirm holds the tape to the planned positions.
        #[test]
        fn a_refusal_of_a_later_block_of_an_earlier_file_returns_to_that_file() {
            const SMALL: u64 = 4096;
            for stored in [false, true] {
                let f = make_fixture();
                let mut inputs = f.inputs.clone();
                inputs.block_size = SMALL;
                inputs.enospc_buffer = SMALL;
                inputs.usable_bytes = 1 << 30;
                let dir = tempfile::tempdir().unwrap();
                let built = build::build(&inputs, dir.path()).unwrap();
                let restore_sh = &built.layout.entries[2];
                assert!(
                    restore_sh.on_tape_bytes(SMALL).unwrap() >= 5 * SMALL,
                    "positive control: file 2 is several blocks"
                );
                let at = LbpRefusalAt {
                    stored_before_refusing: stored,
                    ..LbpRefusalAt::deferred(2, 3, 4)
                };
                let mut store = MemStore::new(SMALL as usize)
                    .with_protection(Protection::Lbp { reads: true })
                    .with_lbp_refusal(at);
                let planned = built
                    .into_validated(&f.keys, SliceCheck::Size, &mut store)
                    .unwrap()
                    .plan(&f.conn, f.volume_id, &f.units)
                    .unwrap();
                let outcome = planned
                    .execute_checking(&f.conn, &mut store, || false)
                    .unwrap();
                let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
                assert_eq!(retries(&f.conn), ["2"], "{at:?}");
                match sealed
                    .confirm(&f.conn, &mut store, Tier::Integrity)
                    .unwrap()
                {
                    ConfirmOutcome::Sealed(_) => {}
                    ConfirmOutcome::Quarantined(q) => panic!("quarantined: {:?}", q.reason),
                    ConfirmOutcome::Inconclusive(i) => {
                        panic!("inconclusive: {:?}", i.evidence.mismatches)
                    }
                }
            }
        }

        /// The same rule at the seal: the second refusal is an error that
        /// names the path, never an abort, and nothing of the seal counts.
        #[test]
        fn a_second_refusal_at_the_seal_is_an_error_naming_the_path() {
            let f = make_fixture();
            let mut store = lbp_store()
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SEAL))
                .with_lbp_refusal(LbpRefusalAt::deferred(SEAL, 0, SEAL));
            let (outcome, f) = execute(f, &mut store);
            let err = match ready(outcome).seal_with_retry(&f.conn, &mut store) {
                Err(e) => e,
                Ok(_) => panic!("a second refusal must not seal"),
            };
            assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("second write the drive refused"), "{msg}");
            assert!(msg.contains("host-to-drive path"), "{msg}");
            assert_eq!(retries(&f.conn), ["9"]);
            assert_eq!(
                store.syncs.iter().filter(|s| **s).count(),
                0,
                "no seal on the tape"
            );
        }

        /// Review round 9 W1 (ADR-0012 item 359): the seal's second refusal
        /// carries item 174's text on both exits, the re-send's and the
        /// seal's own after a resume's retry.
        #[test]
        fn a_second_refusal_in_the_seals_resend_names_the_path() {
            let f = make_fixture();
            let mut store = lbp_store()
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SEAL))
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let err = match ready(outcome).seal_with_retry(&f.conn, &mut store) {
                Err(e) => e,
                Ok(_) => panic!("a second refusal must not seal"),
            };
            assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("second write the drive refused"), "{msg}");
            assert!(msg.contains("host-to-drive path"), "{msg}");
        }

        // ── ADR-0012 item 186: a session that saw an LBP refusal confirms
        //    in full before its tape counts ──

        /// Each `write_lbp_refusal` event's details, in the order logged.
        fn refusals(conn: &Connection) -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT details FROM events WHERE action = 'write_lbp_refusal'
                     ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        }

        /// A refusal event's details: the tape file whose write the drive
        /// refused, and whether the run's one retry (item 174) was still
        /// unspent when the session met it.
        fn refusal(refused_in: u32, retry_due: bool) -> String {
            format!("{{\"refused_in\": {refused_in}, \"retry_due\": {retry_due}}}")
        }

        /// The tier each of the volume's confirms recorded, in order.
        fn verify_types(conn: &Connection, volume_id: i64) -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT verify_type FROM verification_sessions WHERE volume_id = ?1
                     ORDER BY id",
                )
                .unwrap();
            stmt.query_map(params![volume_id], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        }

        /// The line the confirm says when it reads every file back because
        /// of a refusal.
        const FULL_AFTER_REFUSAL: &str = "the drive refused a write with Logical Block \
             Protection armed in this session: the confirm reads every file back (ADR-0012 \
             item 186)";

        /// The confirm `volume write` and `volume resume` ask for without
        /// `--full-confirm` (`Tier::write_confirm(false)`), and it passes.
        fn confirm_asking_quick(f: &Fixture2, sealed: SealedPending, store: &mut dyn Store) {
            match sealed
                .confirm(&f.conn, store, Tier::write_confirm(false))
                .unwrap()
            {
                ConfirmOutcome::Sealed(_) => {}
                ConfirmOutcome::Quarantined(q) => panic!("quarantined: {:?}", q.reason),
                ConfirmOutcome::Inconclusive(i) => {
                    panic!("inconclusive: {:?}", i.evidence.mismatches)
                }
            }
        }

        /// A `MemStore` that cannot tell where the drive stopped:
        /// `logical_position` is the trait's default, `Ok(None)`.
        struct PositionUnknown(MemStore);

        impl Store for PositionUnknown {
            crate::delegate_store!(0: capacity, execute, early_warning, protection, arm_read_check, read_file, reposition_for_resume, reposition_at_most, blank_at_bot, eod_at_or_before, files_on_medium);
            fn logical_position(&mut self) -> Result<Option<u64>> {
                Ok(None)
            }
        }

        /// Item 186, the run that saw the refusal: item 174 retried it and
        /// the session sealed, and the confirm asked for is the quick one;
        /// the confirm reads every file back, records `full`, and says why,
        /// once on stderr and once in the session log.
        #[test]
        fn a_refusal_retried_and_sealed_confirms_in_full_unasked() {
            let f = make_fixture();
            let mut store =
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
            assert_eq!(retries(&f.conn), ["9"], "positive control: retried, sealed");
            assert_eq!(refusals(&f.conn), [refusal(SLICE_2, true)]);
            let ((), heard) =
                crate::progress::heard::during(|| confirm_asking_quick(&f, sealed, &mut store));
            assert_eq!(verify_types(&f.conn, f.volume_id), ["full"]);
            assert_eq!(
                heard.count(FULL_AFTER_REFUSAL),
                (1, 1),
                "{:?} {:?}",
                heard.stderr,
                heard.log
            );
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["completed"]);
        }

        /// The control: the same session with no refusal, asking for the
        /// quick confirm, gets the quick confirm, and nothing is said.
        #[test]
        fn a_session_with_no_refusal_confirms_as_asked() {
            let f = make_fixture();
            let mut store = lbp_store();
            let (outcome, f) = execute(f, &mut store);
            let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
            assert!(refusals(&f.conn).is_empty());
            let ((), heard) =
                crate::progress::heard::during(|| confirm_asking_quick(&f, sealed, &mut store));
            assert_eq!(verify_types(&f.conn, f.volume_id), ["quick"]);
            assert_eq!(heard.count("ADR-0012 item 186"), (0, 0));
        }

        /// Item 186 across a restart: two refusals left the session
        /// `interrupted`; the session `volume resume` continues is rebuilt
        /// from the catalog alone (nothing of the first run's memory), and
        /// its confirm, asked quick, is the full one.
        #[test]
        fn a_resume_after_two_refusals_confirms_in_full_unasked() {
            let f = make_fixture();
            let mut store = lbp_store()
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1))
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let ExecuteOutcome::Interrupted(interrupted) = outcome else {
                panic!("expected Interrupted");
            };
            drop(interrupted);
            assert_eq!(
                refusals(&f.conn),
                [refusal(SLICE_1, true), refusal(SLICE_2, false)],
                "the second refusal is recorded too"
            );
            let rehydrated = InterruptedSession::rehydrate(&f.conn, f.volume_id)
                .unwrap()
                .expect("an interrupted session to resume");
            let ResumeOutcome::Ready(ready) = rehydrated
                .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("expected Ready after the resume");
            };
            let sealed = ready.seal_with_retry(&f.conn, &mut store).unwrap();
            confirm_asking_quick(&f, sealed, &mut store);
            assert_eq!(verify_types(&f.conn, f.volume_id), ["full"]);
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["completed"]);
        }

        /// Item 186's case: the drive reported a refusal of slice_1's block
        /// late, in slice_2's write, and the store cannot tell where the
        /// drive stopped. Nothing is retried and nothing marks slice_1, which
        /// the catalog still records `written`. The resume of that session,
        /// rebuilt from the catalog, asks for the quick confirm and gets the
        /// full one.
        #[test]
        fn a_resume_after_a_refusal_the_store_could_not_place_confirms_in_full() {
            let f = make_fixture();
            let mut store = PositionUnknown(
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2)),
            );
            let Fixture {
                conn,
                built,
                keys,
                units,
                volume_id,
                inputs: _,
                _slices_dir,
                _session_dir,
            } = f;
            let planned = built
                .into_validated(&keys, SliceCheck::Size, &mut store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap();
            let outcome = planned
                .execute_checking(&conn, &mut store, || false)
                .unwrap();
            let ExecuteOutcome::Interrupted(interrupted) = outcome else {
                panic!("expected Interrupted");
            };
            let reason = interrupted.reason().unwrap().to_string();
            assert!(
                reason.contains("cannot tell where the drive stopped"),
                "{reason}"
            );
            drop(interrupted);
            assert!(retries(&conn).is_empty(), "nothing was retried");
            assert_eq!(
                slice_statuses(&conn),
                ["written", "pending"],
                "nothing marks slice_1"
            );
            assert_eq!(
                refusals(&conn),
                [refusal(SLICE_2, true)],
                "the retry was due; `write_lbp_retry` says it was not made"
            );

            let rehydrated = InterruptedSession::rehydrate(&conn, volume_id)
                .unwrap()
                .expect("an interrupted session to resume");
            let ResumeOutcome::Ready(ready) = rehydrated
                .resume_checking(&conn, &keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            else {
                panic!("expected Ready after the resume");
            };
            let sealed = ready.seal_with_retry(&conn, &mut store).unwrap();
            let f = Fixture2 {
                conn,
                keys,
                volume_id,
                _slices_dir,
                _session_dir,
            };
            confirm_asking_quick(&f, sealed, &mut store);
            assert_eq!(verify_types(&f.conn, f.volume_id), ["full"]);
        }

        /// A `MemStore` that notes every file it reads, and has a signal
        /// arrive right after it reads `stop_after`.
        struct ReadsNoted {
            inner: MemStore,
            stop_after: Option<u32>,
            reads: Vec<u32>,
        }

        impl Store for ReadsNoted {
            crate::delegate_store!(inner: capacity, execute, early_warning, protection, logical_position, arm_read_check, reposition_for_resume, reposition_at_most, blank_at_bot, eod_at_or_before, files_on_medium);
            fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
                self.reads.push(position);
                let r = self.inner.read_file(position, sink);
                if self.stop_after == Some(position) {
                    crate::signal::interrupt_this_thread(true);
                }
                r
            }
        }

        /// Item 186 with #410: the full readback a refusal made of a confirm
        /// asked quick, stopped by a signal after file 5, is continued by the
        /// confirm of the `volume resume` that follows, asked quick too: the
        /// files it read back clean are not read again, and both record
        /// `full`.
        #[test]
        fn a_full_readback_a_refusal_made_and_a_signal_stopped_is_continued_by_the_resume() {
            const K: u32 = 5;
            let f = make_fixture();
            let mut store =
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2));
            let (outcome, f) = execute(f, &mut store);
            let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
            let mut store = ReadsNoted {
                inner: store,
                stop_after: Some(K),
                reads: Vec::new(),
            };
            let r = sealed.confirm(&f.conn, &mut store, Tier::write_confirm(false));
            crate::signal::interrupt_this_thread(false);
            assert!(
                matches!(r, Err(TapectlError::Interrupted(_))),
                "the first confirm stops on the signal: {:?}",
                r.err()
            );
            assert_eq!(verify_types(&f.conn, f.volume_id), ["full"]);
            let checkpointed: Vec<u32> = f
                .conn
                .prepare("SELECT position FROM readback_checkpoints ORDER BY position")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(checkpointed, [0, 1, 2, 4, 5], "positive control");

            // What the startup sweep does for a process that stopped
            // mid-confirm.
            f.conn
                .execute(
                    "UPDATE writes SET status = 'interrupted' WHERE volume_id = ?1",
                    params![f.volume_id],
                )
                .unwrap();
            store.stop_after = None;
            let pending = match InterruptedSession::rehydrate(&f.conn, f.volume_id)
                .unwrap()
                .expect("resumable")
                .resume_checking(&f.conn, &f.keys, SliceCheck::Size, &mut store, || false)
                .unwrap()
            {
                ResumeOutcome::Confirming(p) => p,
                _ => panic!("expected Confirming on this session's own sealed tape"),
            };
            store.reads.clear();
            match pending
                .confirm(&f.conn, &mut store, Tier::write_confirm(false))
                .unwrap()
            {
                ConfirmOutcome::Sealed(_) => {}
                ConfirmOutcome::Quarantined(q) => panic!("quarantined: {:?}", q.reason),
                ConfirmOutcome::Inconclusive(i) => {
                    panic!("inconclusive: {:?}", i.evidence.mismatches)
                }
            }
            assert_eq!(verify_types(&f.conn, f.volume_id), ["full", "full"]);
            for p in checkpointed {
                assert!(
                    !store.reads.contains(&p),
                    "file {p} read back clean before: {:?}",
                    store.reads
                );
            }
            assert!(
                (K + 1..SEAL).all(|p| store.reads.contains(&p)),
                "the files after {K} are read back: {:?}",
                store.reads
            );
            assert_eq!(statuses_on(&f.conn, f.volume_id), ["completed"]);
        }

        /// Every refusal is recorded where the session meets it, its retry
        /// due or not: in the execute loop, at the seal, at a seal after the
        /// run's one retry, and one whose position no file of the run holds
        /// (its retry was due and could not be made). The re-send's is
        /// [`a_refusal_in_the_resend_before_a_retried_seal_is_recorded`].
        #[test]
        fn every_refusal_the_session_meets_is_recorded() {
            for (ats, want) in [
                (
                    vec![
                        LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1),
                        LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2),
                    ],
                    vec![refusal(SLICE_1, true), refusal(SLICE_2, false)],
                ),
                (
                    vec![
                        LbpRefusalAt::deferred(SLICE_2, 0, SEAL),
                        LbpRefusalAt::deferred(SEAL, 0, SEAL),
                    ],
                    vec![refusal(SEAL, true), refusal(SEAL, false)],
                ),
                (
                    vec![
                        LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1),
                        LbpRefusalAt::deferred(SEAL, 0, SEAL),
                    ],
                    vec![refusal(SLICE_1, true), refusal(SEAL, false)],
                ),
                (
                    vec![LbpRefusalAt::deferred(SLICE_1, 1_000, SLICE_1)],
                    vec![refusal(SLICE_1, true)],
                ),
            ] {
                let f = make_fixture();
                let mut store = lbp_store();
                for at in &ats {
                    store = store.with_lbp_refusal(*at);
                }
                let (outcome, f) = execute(f, &mut store);
                if let ExecuteOutcome::Ready(ready) = outcome {
                    let _ = ready.seal_with_retry(&f.conn, &mut store);
                }
                assert_eq!(refusals(&f.conn), want, "{ats:?}");
                let on_volume: i64 = f
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM events WHERE action = 'write_lbp_refusal'
                         AND entity_type = 'volume' AND entity_id = ?1",
                        params![f.volume_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(on_volume as usize, want.len(), "on the volume: {ats:?}");
            }
        }

        /// The re-send before a retried seal: the seal's write surfaced a
        /// refusal of slice_2's block, the session returned to slice_2, and
        /// the drive refused slice_2's first block again as it was re-sent
        /// (counted from the open, re-sent blocks too). Both are recorded.
        #[test]
        fn a_refusal_in_the_resend_before_a_retried_seal_is_recorded() {
            let f = make_fixture();
            let blocks_through_slice_2: u64 = f.built.layout.entries[..SEAL as usize]
                .iter()
                .map(|e| e.on_tape_bytes(BS).unwrap() / BS)
                .sum();
            let mut store = lbp_store()
                .with_lbp_refusal(LbpRefusalAt::deferred(SLICE_2, 0, SEAL))
                .with_lbp_corrupt_blocks(&[blocks_through_slice_2 + 1]);
            let (outcome, f) = execute(f, &mut store);
            assert!(
                refusals(&f.conn).is_empty(),
                "positive control: nothing refused before the seal"
            );
            let err = match ready(outcome).seal_with_retry(&f.conn, &mut store) {
                Err(e) => e,
                Ok(_) => panic!("a refusal in the re-send must not seal"),
            };
            assert!(matches!(err, TapectlError::LbpRefusal(_)), "{err:?}");
            assert_eq!(retries(&f.conn), ["9"], "the seal's refusal was retried");
            assert_eq!(
                refusals(&f.conn),
                [refusal(SEAL, true), refusal(SLICE_2, false)]
            );
        }

        /// A `MemStore` that answers the drive's position `answers` times,
        /// then panics when it is asked again.
        struct PositionPanics {
            inner: MemStore,
            answers: u32,
        }

        const POSITION_ASKED: &str = "the test double: the drive's position was asked";

        impl Store for PositionPanics {
            crate::delegate_store!(inner: capacity, execute, early_warning, protection, arm_read_check, read_file, reposition_for_resume, reposition_at_most, blank_at_bot, eod_at_or_before, files_on_medium);
            fn logical_position(&mut self) -> Result<Option<u64>> {
                if self.answers == 0 {
                    panic!("{POSITION_ASKED}");
                }
                self.answers -= 1;
                self.inner.logical_position()
            }
        }

        /// Item 186's order: a refusal is on the volume before the session
        /// asks the drive where it stopped, so a process killed in item
        /// 174's READ POSITION, demote or reposition still leaves the
        /// record. The double panics at the position it is not to answer,
        /// standing in for that kill; the event is already in the catalog.
        /// In the execute loop's retry and its second refusal, and at the
        /// seal's first refusal and its second.
        #[test]
        fn a_refusal_is_recorded_before_the_drives_position_is_asked() {
            for (ats, answers, want) in [
                (
                    vec![LbpRefusalAt::deferred(SLICE_2, 0, SLICE_2)],
                    0,
                    vec![refusal(SLICE_2, true)],
                ),
                (
                    vec![
                        LbpRefusalAt::deferred(SLICE_1, 0, SLICE_1),
                        LbpRefusalAt::deferred(SLICE_1, 0, SLICE_2),
                    ],
                    1,
                    vec![refusal(SLICE_1, true), refusal(SLICE_2, false)],
                ),
                (
                    vec![LbpRefusalAt::deferred(SLICE_2, 0, SEAL)],
                    0,
                    vec![refusal(SEAL, true)],
                ),
                (
                    vec![
                        LbpRefusalAt::deferred(SLICE_2, 0, SEAL),
                        LbpRefusalAt::deferred(SEAL, 0, SEAL),
                    ],
                    1,
                    vec![refusal(SEAL, true), refusal(SEAL, false)],
                ),
            ] {
                let f = make_fixture();
                let mut inner = lbp_store();
                for at in &ats {
                    inner = inner.with_lbp_refusal(*at);
                }
                let mut store = PositionPanics { inner, answers };
                let Fixture {
                    conn,
                    built,
                    keys,
                    units,
                    volume_id,
                    ..
                } = f;
                let planned = built
                    .into_validated(&keys, SliceCheck::Size, &mut store)
                    .unwrap()
                    .plan(&conn, volume_id, &units)
                    .unwrap();
                let killed =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match planned.execute_checking(&conn, &mut store, || false) {
                            Ok(ExecuteOutcome::Ready(ready)) => {
                                let _ = ready.seal_with_retry(&conn, &mut store);
                            }
                            Ok(_) => {}
                            Err(e) => panic!("execute: {e}"),
                        }
                    }));
                let payload = killed.expect_err("positive control: the position was asked");
                let said = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_default();
                assert_eq!(said, POSITION_ASKED, "{ats:?}");
                assert_eq!(refusals(&conn), want, "{ats:?}");
            }
        }

        /// A refusal's text runs into the advice as one sentence each: the
        /// device's text (`lbp::refusal_text`) ends with its own period and
        /// gets no second (it read `failed".. This is the second`); a text
        /// without one, as the test double's, gets one.
        #[test]
        fn a_refusal_and_its_advice_read_as_sentences() {
            let eio = std::io::Error::from_raw_os_error(nix::libc::EIO);
            let device = TapectlError::LbpRefusal(crate::tape::lbp::refusal_text("write", &eio));
            let said = second_refusal(9, &device);
            assert!(
                said.contains("check failed\". This is the second write the drive refused"),
                "{said}"
            );
            assert!(!said.contains(".."), "{said}");
            let double = TapectlError::LbpRefusal("write: refused (the test double)".into());
            let said = second_refusal(9, &double);
            assert!(
                said.contains("(the test double). This is the second write"),
                "{said}"
            );
            assert_eq!(as_sentence(&"x."), "x.");
            assert_eq!(as_sentence(&"x"), "x.");
        }

        /// A position the plan does not place in a file this run wrote is no
        /// basis for a retry: the session is `interrupted` exactly as a
        /// failed write is today (#408), the refused file `pending`.
        #[test]
        fn a_refusal_the_drives_position_does_not_place_is_not_retried() {
            let f = make_fixture();
            let mut store =
                lbp_store().with_lbp_refusal(LbpRefusalAt::deferred(SLICE_1, 1_000, SLICE_1));
            let (outcome, f) = execute(f, &mut store);
            let ExecuteOutcome::Interrupted(i) = outcome else {
                panic!("expected Interrupted");
            };
            let reason = i.reason().unwrap();
            assert!(reason.contains("It was not retried"), "{reason}");
            assert!(reason.contains("not in a file this run wrote"), "{reason}");
            assert!(retries(&f.conn).is_empty());
            assert_eq!(slice_statuses(&f.conn), ["pending", "pending"]);
        }

        /// The drive's position, in blocks and filemarks, maps to the
        /// planned file holding it by the Layout's own sizes.
        #[test]
        fn the_drives_position_maps_to_the_planned_file_holding_it() {
            let f = make_fixture();
            let mut layout = f.built.layout.clone();
            // Slice_1 is made four blocks: 8 one-block files and their
            // filemarks before it (16 objects), then 4 blocks and its mark.
            layout.entries[SLICE_1 as usize].size_bytes = Some(3 * BS + 1);
            assert_eq!(planned_file_at(&layout, 0), Some(0));
            assert_eq!(planned_file_at(&layout, 1), Some(0), "file 0's filemark");
            assert_eq!(planned_file_at(&layout, 15), Some(7));
            for lba in 16..=20 {
                assert_eq!(planned_file_at(&layout, lba), Some(SLICE_1), "{lba}");
            }
            assert_eq!(planned_file_at(&layout, 21), Some(SLICE_2));
            assert_eq!(planned_file_at(&layout, 23), Some(SEAL));
            assert_eq!(planned_file_at(&layout, 25), None, "past the plan");
        }

        /// Migration 041's record: a run on an armed store records `on`; one
        /// that could not arm records `off` with the reason; a test double
        /// that was never asked records nothing. A change writes an event.
        #[test]
        fn a_run_records_whether_lbp_ran_on_the_volume() {
            for (protection, want) in [
                (
                    Protection::Lbp { reads: true },
                    (Some("on".to_string()), None),
                ),
                (
                    Protection::Unavailable("st cannot carry it".into()),
                    (
                        Some("off".to_string()),
                        Some("st cannot carry it".to_string()),
                    ),
                ),
                (Protection::NotApplicable, (None, None)),
            ] {
                let f = make_fixture();
                let mut store = MemStore::new(BS as usize).with_protection(protection.clone());
                let (outcome, f) = execute(f, &mut store);
                let sealed = ready(outcome).seal_with_retry(&f.conn, &mut store).unwrap();
                assert_sealed(&f, sealed, &mut store);
                assert_eq!(write_lbp(&f.conn, f.volume_id), want, "{protection:?}");
                let events: i64 = f
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM events WHERE action = 'write_lbp'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(events, i64::from(want.0.is_some()), "{protection:?}");
            }
        }

        /// A session's runs merge: `on`, then a resume on a drive that could
        /// not arm, is `mixed`, and the note says which run lacked it.
        #[test]
        fn an_interrupted_run_resumed_without_lbp_records_mixed() {
            let f = make_fixture();
            let mut store = lbp_store();
            let Fixture {
                conn,
                built,
                keys,
                units,
                volume_id,
                ..
            } = f;
            let planned = built
                .into_validated(&keys, SliceCheck::Size, &mut store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap();
            let calls = AtomicU32::new(0);
            let interrupted = match planned
                .execute_checking(&conn, &mut store, move || {
                    calls.fetch_add(1, Ordering::SeqCst) >= 9
                })
                .unwrap()
            {
                ExecuteOutcome::Interrupted(i) => i,
                _ => panic!("expected Interrupted"),
            };
            assert_eq!(write_lbp(&conn, volume_id), (Some("on".into()), None));

            let mut off = MemStore::new(BS as usize)
                .with_protection(Protection::Unavailable("no sg node".into()));
            off.files = store.files.clone();
            off.syncs = store.syncs.clone();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&conn, &keys, SliceCheck::Size, &mut off, || false)
                .unwrap()
            else {
                panic!("expected Ready");
            };
            ready.seal_with_retry(&conn, &mut off).unwrap();
            assert_eq!(
                write_lbp(&conn, volume_id),
                (
                    Some("mixed".into()),
                    Some("a run of this session wrote without it: no sg node".into())
                )
            );
        }

        /// The coordinator's 388b addition 1, through a session: a first run
        /// that recorded nothing (a store that was never asked, as a tapectl
        /// before 1.7.2 never asked) wrote slice 1, and a resume on a store
        /// with LBP armed records `mixed`, never `on`. Its control is
        /// `a_run_records_whether_lbp_ran_on_the_volume`: nothing written
        /// before, and LBP's run records `on`.
        #[test]
        fn a_resume_of_a_run_that_recorded_nothing_records_mixed() {
            let f = make_fixture();
            let mut store = MemStore::new(BS as usize);
            let Fixture {
                conn,
                built,
                keys,
                units,
                volume_id,
                ..
            } = f;
            let planned = built
                .into_validated(&keys, SliceCheck::Size, &mut store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap();
            let calls = AtomicU32::new(0);
            let interrupted = match planned
                .execute_checking(&conn, &mut store, move || {
                    calls.fetch_add(1, Ordering::SeqCst) >= 9
                })
                .unwrap()
            {
                ExecuteOutcome::Interrupted(i) => i,
                _ => panic!("expected Interrupted"),
            };
            assert_eq!(write_lbp(&conn, volume_id), (None, None));
            let written: i64 = conn
                .query_row(
                    "SELECT COUNT(DISTINCT stage_slice_id) FROM write_positions
                     WHERE status = 'written'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                written >= 1,
                "positive control: the first run wrote a slice"
            );

            let mut on = lbp_store();
            on.files = store.files.clone();
            on.syncs = store.syncs.clone();
            let ResumeOutcome::Ready(ready) = interrupted
                .resume_checking(&conn, &keys, SliceCheck::Size, &mut on, || false)
                .unwrap()
            else {
                panic!("expected Ready");
            };
            ready.seal_with_retry(&conn, &mut on).unwrap();
            assert_eq!(
                write_lbp(&conn, volume_id),
                (
                    Some("mixed".into()),
                    Some(EARLIER_RUN_UNRECORDED.to_string())
                )
            );
        }

        /// A run that wrote nothing records nothing.
        #[test]
        fn a_run_interrupted_before_its_first_entry_records_nothing() {
            let f = make_fixture();
            let mut store = lbp_store();
            let Fixture {
                conn,
                built,
                keys,
                units,
                volume_id,
                ..
            } = f;
            let planned = built
                .into_validated(&keys, SliceCheck::Size, &mut store)
                .unwrap()
                .plan(&conn, volume_id, &units)
                .unwrap();
            let outcome = planned
                .execute_checking(&conn, &mut store, || true)
                .unwrap();
            assert!(matches!(outcome, ExecuteOutcome::Interrupted(_)));
            assert_eq!(write_lbp(&conn, volume_id), (None, None));
        }

        #[test]
        fn the_merge_of_a_sessions_runs() {
            assert_eq!(merge_write_lbp(None, None, "on", None, false), ("on", None));
            assert_eq!(
                merge_write_lbp(None, None, "off", Some("why"), false),
                ("off", Some("why".into()))
            );
            assert_eq!(
                merge_write_lbp(Some("on"), None, "on", None, false),
                ("on", None)
            );
            assert_eq!(
                merge_write_lbp(Some("off"), Some("old"), "off", Some("new"), false),
                ("off", Some("new".into()))
            );
            assert_eq!(
                merge_write_lbp(Some("on"), None, "off", Some("why"), false),
                (
                    "mixed",
                    Some("a run of this session wrote without it: why".into())
                )
            );
            assert_eq!(
                merge_write_lbp(Some("off"), Some("why"), "on", None, false),
                (
                    "mixed",
                    Some("an earlier run of this session wrote without it: why".into())
                )
            );
            assert_eq!(
                merge_write_lbp(Some("mixed"), Some("kept"), "on", None, false),
                ("mixed", Some("kept".into()))
            );
        }

        /// The coordinator's 388b addition 1: no record while an earlier run
        /// of the session wrote is a run by a tapectl before 1.7.2, which
        /// never armed LBP: this run's `on` is `mixed`, its `off` stays
        /// `off`, and a recorded word is merged as before. Nothing written
        /// before (the control) is this run's word alone.
        #[test]
        fn an_unrecorded_earlier_run_is_one_without_lbp() {
            assert_eq!(
                merge_write_lbp(None, None, "on", None, true),
                ("mixed", Some(EARLIER_RUN_UNRECORDED.to_string()))
            );
            assert_eq!(
                merge_write_lbp(None, None, "off", Some("why"), true),
                ("off", Some("why".into()))
            );
            assert_eq!(
                merge_write_lbp(Some("on"), None, "on", None, true),
                ("on", None),
                "a recorded earlier run is merged by its word"
            );
            assert_eq!(merge_write_lbp(None, None, "on", None, false), ("on", None));
        }

        /// Item 175's switch, both settings: under `AllReads` every open armed
        /// LBP_R and the confirm asks nothing; under the fallback policy the
        /// confirm arms it only when every run wrote with LBP.
        #[test]
        fn the_confirm_arms_the_read_check_only_under_the_fallback_after_an_lbp_write() {
            let conn = db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes,
                                      status)
                 VALUES ('RC-1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'initialized')",
                [],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            for (write_lbp, policy, armed) in [
                (Some("on"), LbpReadPolicy::AllReads, false),
                (Some("on"), LbpReadPolicy::OnlyConfirmOfLbpWrite, true),
                (Some("mixed"), LbpReadPolicy::OnlyConfirmOfLbpWrite, false),
                (Some("off"), LbpReadPolicy::OnlyConfirmOfLbpWrite, false),
                (None, LbpReadPolicy::OnlyConfirmOfLbpWrite, false),
            ] {
                conn.execute(
                    "UPDATE volumes SET write_lbp = ?1 WHERE id = ?2",
                    params![write_lbp, id],
                )
                .unwrap();
                let mut store = lbp_store();
                assert_eq!(
                    arm_read_check_for_confirm(&conn, &mut store, id, policy).unwrap(),
                    armed,
                    "{write_lbp:?} {policy:?}"
                );
                assert_eq!(store.read_check_armed, armed, "{write_lbp:?} {policy:?}");
            }
        }
    }

    // --- ADR-0012 item 344: the reads the write path's contact makes -----
    //
    // Pinned before the contact read File 0 and the seal through the tape
    // map, and unchanged by it: the tape's motions (FakeTape's ops) and the
    // questions asked of the store that move no tape (the journal), in
    // order. `cost_budget` does not run this contact.
    mod contact_read_pins {
        use super::*;
        use crate::store::journal::{Call, StoreJournal};
        use crate::tape::fake::{FakeTape, Op};

        /// The contact over `files` on a FakeTape whose reads at `unreadable`
        /// fail, under a journal: the outcome, the ops and the calls.
        fn contact_on(
            files: Vec<Vec<u8>>,
            unreadable: &[u32],
            seal_position: Option<u32>,
        ) -> (ContactOutcome, Vec<Op>, Vec<Call>) {
            let fake = FakeTape::with_files(files, BS as usize);
            fake.state().unreadable.extend_from_slice(unreadable);
            let store = crate::store::TapeStore::from_ops(fake.boxed(), 0).unwrap();
            fake.clear_ops();
            let mut journal = StoreJournal::new(store);
            let outcome =
                check_tape_contact(&mut journal, CONTACT_LABEL, CONTACT_UUID, seal_position);
            (outcome, fake.ops(), journal.calls)
        }

        /// File 0 naming the seal at `m`, then files 1 to `last`.
        fn tape_to(m: u32, last: u32) -> Vec<Vec<u8>> {
            let mut files = vec![contact_id_thunk_bytes(
                CONTACT_LABEL,
                CONTACT_UUID,
                m as i32 + 1,
            )];
            files.extend((1..=last).map(|p| vec![p as u8; 64]));
            files
        }

        /// The tape's own pointer is the caller's position, so the seal is
        /// located once (#403): File 0, then the seal, and nothing else.
        #[test]
        fn the_contact_reads_of_a_sealed_tape_are_pinned() {
            let m = 6;
            let mut files = tape_to(m, m - 1);
            files.push(fixture_seal(CONTACT_LABEL, m, "deadbeef"));
            let (outcome, ops, calls) = contact_on(files, &[], Some(m));
            assert_eq!(outcome, ContactOutcome::AlreadySealed { seal_position: m });
            assert_eq!(calls, [Call::ReadFileHead(0), Call::ReadFileHead(m)]);
            assert_eq!(ops, [Op::ReadHead(0), Op::Space(5), Op::ReadHead(6)]);
        }

        /// Rule 6's fallback: a read at the plan, the medium asked where it
        /// ends and how many files it holds, then the read of K+1.
        #[test]
        fn the_contact_reads_of_a_short_sealed_tape_are_pinned() {
            let (k, m) = (6, 12);
            let mut files = tape_to(m, k);
            files.push(fixture_short_seal(CONTACT_LABEL, k, "deadbeef"));
            let (outcome, ops, calls) = contact_on(files, &[], Some(m));
            assert_eq!(
                outcome,
                ContactOutcome::AlreadySealed {
                    seal_position: k + 1
                }
            );
            assert_eq!(
                calls,
                [
                    Call::ReadFileHead(0),
                    Call::ReadFileHead(m),
                    Call::EodAtOrBefore(m),
                    Call::FilesOnMedium,
                    Call::ReadFileHead(k + 1),
                ]
            );
            assert_eq!(
                ops,
                [
                    Op::ReadHead(0),
                    Op::Space(11),
                    Op::Rewind,
                    Op::Space(7),
                    Op::ReadHead(7),
                ]
            );
        }

        /// A medium blank at BOT (#400): File 0 fails, the medium is asked
        /// once whether it is blank, then ONE bounded read at the plan, and
        /// no question of where the medium ends or what it holds.
        #[test]
        fn the_contact_reads_of_a_blank_tape_with_a_seal_position_are_pinned() {
            let (outcome, ops, calls) = contact_on(Vec::new(), &[], Some(9));
            assert_eq!(outcome, ContactOutcome::Blank);
            assert_eq!(
                calls,
                [
                    Call::ReadFileHead(0),
                    Call::BlankAtBot,
                    Call::ReadFileHead(9),
                ]
            );
            assert_eq!(
                ops,
                [
                    Op::ReadHead(0),
                    Op::Rewind,
                    Op::Space(1),
                    Op::Rewind,
                    Op::Space(9),
                ]
            );
        }

        /// A seal position that does not read on a medium not shown to end
        /// before it (#460): the read, then where the medium ends, and no
        /// more.
        #[test]
        fn the_contact_reads_of_an_unreadable_seal_are_pinned() {
            let m = 5;
            let mut files = tape_to(m, m - 1);
            files.push(fixture_seal(CONTACT_LABEL, m, "deadbeef"));
            let (outcome, ops, calls) = contact_on(files, &[m], Some(m));
            assert!(
                matches!(outcome, ContactOutcome::SealUnreadable { position, .. } if position == m),
                "{outcome:?}"
            );
            assert_eq!(
                calls,
                [
                    Call::ReadFileHead(0),
                    Call::ReadFileHead(m),
                    Call::EodAtOrBefore(m),
                ]
            );
            assert_eq!(ops, [Op::ReadHead(0), Op::Space(4), Op::ReadHead(5)]);
        }

        /// An oversized file where the seal is planned (#400) is no seal:
        /// read no further than the cap, and nothing else asked.
        #[test]
        fn the_contact_reads_of_an_oversized_seal_file_are_pinned() {
            let m = 5;
            let mut files = tape_to(m, m - 1);
            files.push(vec![
                b'x';
                crate::store::SMALL_FILE_CAP as usize + 2 * BS as usize
            ]);
            let (outcome, ops, calls) = contact_on(files, &[], Some(m));
            assert_eq!(outcome, ContactOutcome::Matches);
            assert_eq!(calls, [Call::ReadFileHead(0), Call::ReadFileHead(m)]);
            assert_eq!(ops, [Op::ReadHead(0), Op::Space(4), Op::ReadHead(5)]);
        }

        /// The contact check finds a tape sealed at `p` exactly when the
        /// tape map's rule 6 (`tape_map::find_seal(..).accepted()`) takes a
        /// seal at `p`, over every shape rule 6 tells apart; at least one
        /// of each answer (the positive controls).
        #[test]
        fn the_contact_check_and_the_map_take_the_same_seals() {
            let (k, m) = (6u32, 12u32);
            let full = |store: &mut MemStore| {
                for (p, f) in tape_to(m, m - 1).into_iter().enumerate() {
                    put_file(store, p, f);
                }
            };
            let short = |store: &mut MemStore| {
                for (p, f) in tape_to(m, k).into_iter().enumerate() {
                    put_file(store, p, f);
                }
            };
            let mut cases: Vec<(&str, Box<dyn Store>)> = Vec::new();
            let mut store = MemStore::new(BS as usize);
            full(&mut store);
            put_file(
                &mut store,
                m as usize,
                fixture_seal(CONTACT_LABEL, m, "deadbeef"),
            );
            cases.push(("full at the plan", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            short(&mut store);
            put_file(
                &mut store,
                k as usize + 1,
                fixture_short_seal(CONTACT_LABEL, k, "deadbeef"),
            );
            cases.push(("short at K+1", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            short(&mut store);
            put_file(
                &mut store,
                k as usize + 1,
                fixture_short_seal_requiring(CONTACT_LABEL, k, "deadbeef", &["unknown-feature"]),
            );
            cases.push(("a refused seal before the plan", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            short(&mut store);
            put_file(
                &mut store,
                k as usize + 1,
                fixture_short_seal(CONTACT_LABEL, k - 1, "deadbeef"),
            );
            cases.push(("a wrong count before the plan", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            full(&mut store);
            put_file(&mut store, m as usize, Vec::new());
            cases.push(("a filemark-only file at the plan", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            full(&mut store);
            put_file(
                &mut store,
                m as usize,
                vec![b'x'; crate::store::SMALL_FILE_CAP as usize + BS as usize],
            );
            cases.push(("an oversized file at the plan", Box::new(store)));
            let mut store = MemStore::new(BS as usize);
            full(&mut store);
            put_file(
                &mut store,
                m as usize,
                fixture_seal(CONTACT_LABEL, m, "deadbeef"),
            );
            cases.push(("an unreadable seal", Box::new(unreadable_at(store, m))));
            cases.push(("an empty medium", Box::new(MemStore::new(BS as usize))));

            let (mut sealed, mut not) = (0, 0);
            for (case, mut store) in cases {
                let outcome =
                    check_tape_contact(store.as_mut(), CONTACT_LABEL, CONTACT_UUID, Some(m));
                let contact = match outcome {
                    ContactOutcome::AlreadySealed { seal_position } => Some(seal_position),
                    _ => None,
                };
                let map = crate::volume::tape_map::find_seal(store.as_mut(), m)
                    .accepted()
                    .map(|(p, _)| p);
                assert_eq!(contact, map, "{case}: {outcome:?}");
                match contact {
                    Some(_) => sealed += 1,
                    None => not += 1,
                }
            }
            assert_eq!((sealed, not), (3, 5));
        }
    }
}
