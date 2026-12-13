//! Batch execution (`docs/design/v2-open-questions.md` §11): "snapshot +
//! stage each unit once → session (§9) on cartridge A → seal + confirm →
//! session on cartridge B → seal + confirm → release staging (GC rule §3.5:
//! only after every planned copy is sealed). Stage once, write N times."
//!
//! Deliberately thin — this reuses `staging::snapshot_create`/
//! `stage_create`, `volume::write::volume_write`, and
//! `staging::clean::clean_staging` wholesale rather than reimplementing any
//! of the write session or the §3.5 GC rule
//! (`docs/design/v2-implementation-plan.md` T10: "Reuse `volume_write`; do
//! NOT reimplement the session").
//!
//! Every copy is a real tape write in production
//! (`volume::write::volume_write` opens a real `TapeStore` device).
//! The two calls that touch the drive go through [`RunDrive`], so a test
//! makes them on a medium in memory and drives the whole run (`collection
//! run`'s tests in `cli::collection`); the mhvtl suites drive a device.

use rusqlite::Connection;

use crate::config::{CollectionConfig, Config, TapectlPaths};
use crate::error::{Result, TapectlError};
use crate::staging::clean::CleanReport;
pub use crate::staging::release::CopyProgress;
use crate::staging::release::ReleaseOutcome;
use crate::staging::view::SourceView;
use crate::volume::layout_model::{PlanClass, PlanItem};

use super::selector::{Batch, BatchRoom, PendingUnit};

/// Which copies of a `collection run` its confirm reads back in full
/// (ADR-0012 2026-10-07 item 31). The default confirm is quick (the front
/// index and the seal), and a run releases staging right after its confirms
/// (item 2), so a full readback is the operator's choice here, per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunConfirm {
    /// No flag: every copy gets the quick confirm.
    #[default]
    Quick,
    /// `--full-confirm`: every copy is read back in full.
    FullEvery,
    /// `--full-confirm-first`: the run's first copy is read back in full,
    /// the others confirmed quickly — the one-copy readback item 2
    /// recommends when the data matters.
    FullFirst,
}

impl RunConfirm {
    /// Whether copy `index` (0 = the run's first) gets the full readback.
    pub fn full_for_copy(self, index: usize) -> bool {
        match self {
            RunConfirm::Quick => false,
            RunConfirm::FullEvery => true,
            RunConfirm::FullFirst => index == 0,
        }
    }
}

/// Outcome of executing one batch.
#[derive(Debug)]
pub struct BatchExecutionReport {
    /// How many units in the batch actually had `stage_create` called for
    /// them this run — NOT `batch.units.len()` (issue #232 item 2): a unit
    /// already staged for this exact content, or one whose on-disk state
    /// reverted back to the live version between plan and run, is a
    /// deliberate no-op in the loop above and must not be counted as
    /// "staged" here.
    pub units_staged: usize,
    /// The units, by name, that the run staged in rounds after the batch the
    /// selector chose, because the staged ones packed smaller than their
    /// estimate and the plan did not yet pass its bound (ADR-0012 item 289).
    pub rounds_staged: Vec<String>,
    pub copies_written: usize,
    /// The whole-set release of the batch's covered units (ADR-0012 item
    /// 217, per unit): `Some` when it ran — over every unit of the batch
    /// when none was short, else over the covered ones — and `None` when no
    /// unit of the batch was covered. See [`crate::staging::release`].
    pub cleaned: Option<CleanReport>,
    /// The units of the batch whose staging this release freed, by name, in
    /// batch order.
    pub released_units: Vec<String>,
    /// The units of the batch still short of their copy floor, and by how
    /// much: their staging was kept.
    pub under_copied: Vec<CopyProgress>,
    /// The per-slice release of the batch's stage sets that hold a range
    /// (1.7.0, #478; ADR-0012 item 129), made whatever `cleaned` says: per
    /// stage set, the slices released (`slices_released`) and those kept
    /// because they are short of copies (`slices_short`), a set whose last
    /// slice went (`sets_cleaned`), and any file it could not remove
    /// (`stranded`, #108). Its counts are never also in `cleaned`. Empty when
    /// no set of the batch spans cartridges, or the release failed.
    pub slices: CleanReport,
    /// `Some` when releasing staging failed after every copy was sealed and
    /// confirmed (a catalog error): the warning naming the unfinished step
    /// and `tapectl stage clean`, which finishes it. The copies stand, so
    /// the run exits as if the release had been retained (ADR-0012
    /// 2026-10-07 item 33); `cleaned` is `None`, `released_units` and
    /// `under_copied` empty and `slices` empty.
    pub release_warning: Option<String>,
    /// The snapshot of the collection root this run's snapshot and stage read
    /// in place of the live one, when the collection has a `snapshot_command`
    /// (ADR-0012 2026-10-16 item 75).
    pub snapshot_path: Option<String>,
    /// `Some` when the collection's `release_command` failed: the warning,
    /// already said on stderr. The run's work stands.
    pub snapshot_release_warning: Option<String>,
    /// What `--move-to` did once the copy was sealed and confirmed
    /// (ADR-0012 item 210): `volume write --move-to`'s own step, before the
    /// release.
    pub(crate) moved: crate::staging::post_seal::MoveAfterWrite,
}

/// The two calls of a `collection run` that touch the drive, as a seam (as
/// `volume write`'s own steps are): what the run does around them — the
/// plan after the init, the staging before the write, the move and the
/// release after it — is then testable with a medium in memory. Production
/// is [`DeviceRunDrive`].
pub trait RunDrive {
    /// `volume init <label>` on the loaded cartridge, by `volume write
    /// --init`'s entry point: a cartridge with no barcode, or its chip serial
    /// as a placeholder, takes the label as its barcode (ADR-0012 item 219).
    fn init(&self, label: &str) -> Result<crate::volume::write::Initialized>;
    /// `volume write <label>` of every staged set; `Ok` only once the tape
    /// is sealed and confirmed. `scope` carries what follows the seal (the
    /// move) into the write session's intent, which `volume resume` keeps
    /// (ADR-0012 item 215).
    fn write(
        &self,
        label: &str,
        full_confirm: bool,
        scope: crate::volume::write::WriteScope,
    ) -> Result<()>;
}

/// [`RunDrive`] on the real drive at `device`.
pub struct DeviceRunDrive<'a> {
    pub conn: &'a Connection,
    pub paths: &'a TapectlPaths,
    pub config: &'a Config,
    pub device: &'a str,
    pub block_size: usize,
    /// `--prewrite-hash`, for every copy.
    pub prewrite_hash: bool,
    /// The global `--yes`: the quiet-host question.
    pub assume_yes: bool,
}

impl RunDrive for DeviceRunDrive<'_> {
    fn init(&self, label: &str) -> Result<crate::volume::write::Initialized> {
        crate::volume::write::volume_init(
            self.conn,
            self.config,
            crate::volume::write::InitRequest::new(label),
            crate::volume::write::WriteDrive::device(self.device, self.block_size),
        )
    }

    fn write(
        &self,
        label: &str,
        full_confirm: bool,
        scope: crate::volume::write::WriteScope,
    ) -> Result<()> {
        // `force = false`: the label is a volume already initialized on its
        // own cartridge (or this run's `--init` just did it), so a contact
        // check refusal means the wrong cartridge is loaded, and must refuse
        // (issue #27).
        crate::volume::write::volume_write(
            self.conn,
            self.paths,
            self.config,
            crate::volume::write::WriteRequest {
                label,
                flags: crate::volume::write::WriteFlags {
                    force: false,
                    allow_missing_escrow: false,
                    prewrite_hash: self.prewrite_hash,
                    full_confirm,
                    assume_yes: self.assume_yes,
                },
                scope,
            },
            crate::volume::write::WriteDrive::device(self.device, self.block_size),
        )
    }
}

/// [`execute_batch_with`] on the real drive at `device` ([`DeviceRunDrive`]),
/// moving nothing: a run without `--move-to`.
#[allow(clippy::too_many_arguments)]
pub fn execute_batch(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    lib: &CollectionConfig,
    batch: &Batch,
    copy_labels: &[String],
    device: &str,
    block_size: usize,
    prewrite_hash: bool,
    confirm: RunConfirm,
    assume_yes: bool,
) -> Result<BatchExecutionReport> {
    let drive = DeviceRunDrive {
        conn,
        paths,
        config,
        device,
        block_size,
        prewrite_hash,
        assume_yes,
    };
    execute_batch_with(
        conn,
        paths,
        config,
        lib,
        batch,
        copy_labels,
        &drive,
        confirm,
        None,
        assume_yes,
    )
}

/// What `collection run` may add to a batch after staging it (ADR-0012 item
/// 289, "the batch after staging"): the selector works from sizes estimated
/// before staging, and the write's plan from the staged sizes, so a batch of
/// units that pack would end by its plan short of the warning. After the
/// batch is staged the run asks the plan, and while the plan has no set that
/// passes its bound and a pending unit remains it stages the next one and
/// asks again.
#[derive(Debug, Clone, Copy)]
pub struct Rounds<'a> {
    /// The destination's whole room, with nothing subtracted for what is
    /// staged ([`super::plan::DestinationBudget::fill_bytes`] and its plan
    /// bound): the plan is asked of the staged bytes themselves.
    pub room: BatchRoom,
    /// The pending units after this batch, in the selector's order.
    pub following: &'a [PendingUnit],
}

/// [`execute_batch_rounds`] with no rounds: the batch the selector chose
/// and nothing more.
#[allow(clippy::too_many_arguments)]
pub fn execute_batch_with(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    lib: &CollectionConfig,
    batch: &Batch,
    copy_labels: &[String],
    drive: &dyn RunDrive,
    confirm: RunConfirm,
    move_to: Option<&str>,
    assume_yes: bool,
) -> Result<BatchExecutionReport> {
    execute_batch_rounds(
        conn,
        paths,
        config,
        lib,
        batch,
        copy_labels,
        drive,
        confirm,
        move_to,
        assume_yes,
        None,
    )
}

/// Execute one batch: stage every unit once, write one session per
/// destination label, move the tape when `--move-to` asks, then release
/// staging.
///
/// `copy_labels` names N **pre-existing** volumes (already `volume init`'d
/// onto their own cartridges) — one per planned copy. This deliberately
/// does not `volume_init` one itself: that writes tape, and choosing and
/// labelling destination cartridges is an operator act. `collection run
/// --init` is that act asked for (ADR-0012 item 210), and its caller runs
/// the init ([`RunDrive::init`]) before planning the batch, since the batch
/// is packed against the capacity the init records.
///
/// `drive` makes the writes ([`RunDrive::write`]; [`DeviceRunDrive`] in
/// production). `move_to` is `--move-to`: each write records it in its
/// session's intent, so a `volume resume` of an interrupted copy keeps it
/// (ADR-0012 item 215), and once the copies are sealed and confirmed the
/// last is moved there by `volume write --move-to`'s own step
/// ([`crate::staging::post_seal::follow_with`]), before the release, as
/// `volume write` does it: what follows judges the tape where it now sits.
/// A move that fails is a warning in the report; the copy stands.
///
/// Copies run strictly sequentially, and the first copy that returns an
/// error aborts the whole batch immediately (via `?`) rather than
/// continuing to the next label. This matters beyond the obvious: `volume
/// write`'s `find_staged_data` scoops up *every* `'staged'` stage_set in the
/// database, not just this batch's — so if this function pressed on to a
/// later batch after leaving a failed copy's stage_sets un-released, that
/// later batch's own `volume_write` call would pick up this batch's still-
/// staged (because-not-yet-fully-sealed) data too. Stopping here, with
/// nothing cleaned, keeps that entanglement from ever happening; the
/// operator investigates the `writes`/`write_positions` rows for the failed
/// copy before retrying (same posture `volume_write` already takes for an
/// unresolved session — see its own doc comment).
///
/// Release (the last step) is post_seal's, over every unit the tape took
/// ([`release_after_copies`]; finding W8, ADR-0012 item 347 Q25): the write
/// carried every staged set, so its release judges each unit it carried,
/// as `volume write`'s does, and **only a unit that already has enough
/// eligible copies to meet its copy floor** is released (per unit since
/// ADR-0012 item 217). This gate did not exist before issue #229 and its
/// absence was a real defect, not a theoretical one: `copy_labels` is
/// always exactly one label (`collection run` refuses more,
/// `docs/adr/0012-...md`'s 2026-09-17 amendment), so this function writes
/// ONE copy and returns. `clean_staging`'s non-force guard only checks that
/// no `writes` row for a stage_set is non-`completed` (a `cut` row, #420,
/// counting as no write at all) — it has no notion of "more copies are
/// still coming" — so with exactly one `completed` row it passes
/// *vacuously* (`default_guard_cleans_when_the_only_planned_copy_completed`
/// pins this). Calling it unconditionally here would release — and unlink —
/// a unit's staged bytes the instant its first copy landed, even when
/// policy wants a second, leaving nothing for the `tapectl volume write
/// <label2>` this module's caller (`cli::collection::cmd_run`) tells the
/// operator to run next. Nor is the release ever `CleanScope::Whole` (issue
/// #248): a unit the tape did not take is never looked at, and a short one
/// it took keeps its own staging and no other's.
///
/// `assume_yes` is the global `--yes`: it answers `volume_write`'s
/// quiet-host pre-flight for every copy (ADR-0012, 2026-09-24 amendment,
/// item 7) and `stage_create`'s question about a staging directory that may
/// be too small (issue #354) for every unit staged.
///
/// `prewrite_hash` is `collection run --prewrite-hash`, handed to every
/// copy's `volume_write` (ADR-0012, 2026-09-30 later amendment), and
/// `confirm` is `collection run --full-confirm` / `--full-confirm-first`,
/// asked per copy ([`RunConfirm::full_for_copy`]; ADR-0012, 2026-10-06 item
/// 1 and 2026-10-07 item 31).
#[allow(clippy::too_many_arguments)]
pub fn execute_batch_rounds(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    lib: &CollectionConfig,
    batch: &Batch,
    copy_labels: &[String],
    drive: &dyn RunDrive,
    confirm: RunConfirm,
    move_to: Option<&str>,
    assume_yes: bool,
    rounds: Option<Rounds<'_>>,
) -> Result<BatchExecutionReport> {
    if batch.units.is_empty() {
        return Err(TapectlError::Other(
            "execute_batch: batch has no units".into(),
        ));
    }
    if copy_labels.is_empty() {
        return Err(TapectlError::Other(
            "execute_batch: at least one destination volume label is required \
             (one per planned copy)"
                .into(),
        ));
    }

    // Stage once: snapshot + stage every unit in this batch, in the
    // batch's own (name-ordered) sequence — from ONE snapshot of the root
    // when the collection has a `snapshot_command` (see [`stage_batch`]),
    // held across the rounds below and released after the last, before any
    // tape is touched (finding W4, ADR-0012 item 347 Q19).
    //
    // ADR-0012 item 289: the plan is asked of the staged bytes, and while it
    // has no set that passes its bound and a pending unit remains, the next
    // unit is staged and the plan asked again. The run then writes once.
    let staged = holding_snapshot(lib, |view| {
        let mut units_staged = stage_units(conn, paths, config, batch, assume_yes, view)?;
        let mut rounds_staged: Vec<String> = Vec::new();
        if let Some(rounds) = rounds {
            let budget = rounds.room.budget();
            for next in rounds.following {
                let total = super::plan::already_staged_on_tape_bytes(conn)?;
                let plan = budget.place(
                    0,
                    &[PlanItem {
                        class: PlanClass::Queued,
                        bytes: total,
                    }],
                );
                if plan.tail().is_some() {
                    break;
                }
                let one = Batch {
                    units: vec![next.clone()],
                    total_bytes: next.size_bytes,
                    padded_bytes: next.size_bytes,
                };
                let more = stage_units(conn, paths, config, &one, assume_yes, view)?;
                if more > 0 {
                    rounds_staged.push(next.name.clone());
                }
                units_staged += more;
            }
        }
        Ok((units_staged, rounds_staged))
    })?;
    let (units_staged, rounds_staged) = staged.staged;

    // Session per copy — sequential, abort-on-first-failure (see doc
    // comment above). Never forced: each `label` is "already `volume
    // init`'d on its own cartridge" (`CollectionCommands::Run`'s own doc
    // comment), so a contact-check refusal here means the wrong physical
    // cartridge got loaded for this batch, which must hard-refuse, not
    // silently override (issue #27). Each records `--move-to` in its
    // session's intent (ADR-0012 item 215).
    let moved_to = move_to.map(|to| to.trim().to_string());
    for (copy, label) in copy_labels.iter().enumerate() {
        drive.write(
            label,
            confirm.full_for_copy(copy),
            crate::volume::write::WriteScope {
                moved_to: moved_to.clone(),
                ..crate::volume::write::StagedScope::Every.into()
            },
        )?;
    }

    // `--move-to`, once every copy is sealed and confirmed, before the
    // release, as `volume write --move-to` does it (ADR-0012 item 210):
    // post_seal's order, the move as typed.
    //
    // Then release staging, per unit, for every unit the tape took (it
    // wrote every staged set): `volume write`'s scope, through post_seal
    // (finding W8) — see `release_after_copies`.
    let (moved, (released, release_warning)) = crate::staging::post_seal::follow_with(
        conn,
        copy_labels.last().map(String::as_str).unwrap_or("?"),
        move_to,
        || release_after_copies(conn, config, copy_labels),
    );

    Ok(BatchExecutionReport {
        units_staged,
        rounds_staged,
        copies_written: copy_labels.len(),
        cleaned: released.cleaned,
        released_units: released.released_units,
        under_copied: released.under_copied,
        slices: released.slices,
        release_warning,
        snapshot_path: staged.snapshot_path,
        snapshot_release_warning: staged.release_warning,
        moved,
    })
}

/// What [`stage_batch`] did.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct StagedBatch {
    /// How many units had `stage_create` called for them.
    pub units_staged: usize,
    /// The snapshot the run read, when the collection has a `snapshot_command`.
    pub snapshot_path: Option<String>,
    /// The `release_command`'s failure, if it failed (already said on stderr).
    pub release_warning: Option<String>,
}

/// The staging half of a batch: take the collection's snapshot if it has a
/// `snapshot_command`, snapshot + stage every unit (reading the snapshot's
/// copy of each folder while recording the real one), then run the
/// `release_command` whether the staging succeeded or not (ADR-0012
/// 2026-10-16 item 75, issue #455).
///
/// A `snapshot_command` that fails refuses the run before any unit is read,
/// and nothing is released: nothing was taken. The release runs here, before
/// `execute_batch` touches a tape, so a snapshot is held for the staging and
/// not for the hours of writing after it. `execute_batch` stages its batch
/// and its rounds under one [`holding_snapshot`] (finding W4); this is that
/// call for a batch alone, with no drive, so it is where the hook is tested.
#[cfg(test)]
pub(crate) fn stage_batch(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    lib: &CollectionConfig,
    batch: &Batch,
    assume_yes: bool,
) -> Result<StagedBatch> {
    let held = holding_snapshot(lib, |view| {
        stage_units(conn, paths, config, batch, assume_yes, view)
    })?;
    Ok(StagedBatch {
        units_staged: held.staged,
        snapshot_path: held.snapshot_path,
        release_warning: held.release_warning,
    })
}

/// What [`holding_snapshot`]'s staging returned, and the snapshot it read.
struct UnderSnapshot<T> {
    staged: T,
    /// The snapshot the run read, when the collection has a `snapshot_command`.
    snapshot_path: Option<String>,
    /// The `release_command`'s failure, if it failed (already said on stderr).
    release_warning: Option<String>,
}

/// Run `stage` once, under ONE snapshot of the collection's root when it has
/// a `snapshot_command` (item 75): taken first, announced, handed to `stage`
/// as the view every unit is read from, and released once `stage` returns,
/// whether it succeeded or not. A run's every round stages inside one call
/// (finding W4), so a run takes one snapshot and releases it once. A
/// `snapshot_command` that fails refuses before `stage` runs: nothing was
/// snapshotted or staged.
fn holding_snapshot<T>(
    lib: &CollectionConfig,
    stage: impl FnOnce(Option<&SourceView>) -> Result<T>,
) -> Result<UnderSnapshot<T>> {
    let held = super::hook::take_snapshot(lib)?;
    if let Some(held) = &held {
        crate::progress::stderr_println(&format!(
            "collection \"{}\": reading each unit from the snapshot at {}; every recorded \
             path stays the unit's real one",
            lib.name,
            held.snapshot_path().display()
        ));
    }
    let view = held.as_ref().map(super::hook::Held::view);
    let staged = stage(view.as_ref());
    let snapshot_path = held
        .as_ref()
        .map(|h| h.snapshot_path().display().to_string());
    let release_warning = held.and_then(super::hook::Held::release);
    Ok(UnderSnapshot {
        staged: staged?,
        snapshot_path,
        release_warning,
    })
}

/// Snapshot + stage every unit of `batch`, reading each from `view`'s
/// snapshot of the root when there is one. Returns how many units had
/// `stage_create` called for them.
fn stage_units(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    batch: &Batch,
    assume_yes: bool,
    view: Option<&SourceView>,
) -> Result<usize> {
    // Snapshot + stage every unit in this batch, in the batch's own
    // (name-ordered) sequence.
    //
    // ADR-0012 / issue #159: `snapshot_create_detailed` may report an
    // existing version instead of minting one. `selector`/`plan` picked
    // this batch from units that looked pending at plan time, but a
    // unit's on-disk state can still match an existing row by the time
    // this loop actually runs — so `minted: false` is a normal outcome
    // here, not an error, and each of its `status` values means something
    // different for staging: explicit arms rather than one blanket
    // "skip if unchanged", which would silently stop staging a snapshot
    // that was created but never staged.
    // Issue #232 item 2: two arms below are deliberate no-ops (already
    // staged; reverted back to current) — `batch.units.len()` counts the
    // whole batch regardless, so a batch of 40 where 3 hit either no-op
    // still reported "40 unit(s) staged". Count only the arms that actually
    // call `stage_create`, and report that instead.
    //
    // Issue #368: with `[staging] jobs` above 1, every unit's snapshot is
    // taken first and the units to stage are then staged that many at once
    // (`staging::jobs::stage_many`). With 1, each unit is staged as soon as
    // its snapshot is taken, as before.
    let parallel = config.staging.jobs > 1;
    let mut to_stage: Vec<crate::staging::jobs::StageJob> = Vec::new();
    let mut stage = |name: &str, snapshot_id: i64| -> Result<()> {
        if parallel {
            to_stage.push(crate::staging::jobs::StageJob {
                unit_name: name.to_string(),
                snapshot_id,
                admission: crate::staging::Admission::Unstaged,
                view: view.cloned(),
            });
        } else {
            crate::staging::stage_create_reading(
                conn,
                paths,
                config,
                snapshot_id,
                assume_yes,
                view,
            )?;
        }
        Ok(())
    };
    let mut units_staged = 0usize;
    for u in &batch.units {
        let outcome =
            crate::staging::snapshot_create_detailed_reading(conn, &u.name, config, view)?;
        match (outcome.minted, outcome.status.as_str()) {
            // A fresh version was minted — always needs staging.
            (true, _) => {
                stage(&u.name, outcome.snapshot_id)?;
                units_staged += 1;
            }
            // Existing but never-staged content (ADR-0012 reuse, Change 3)
            // — the row already exists, but its slices don't yet.
            (false, "created") => {
                stage(&u.name, outcome.snapshot_id)?;
                units_staged += 1;
            }
            // Already staged: a stage_set with live slices exists for this
            // exact content (`stage_set_has_live_slices`) — re-staging
            // would silently produce a second, unrelated copy. Nothing to
            // do for this unit in this batch.
            (false, "staged") => {}
            // The plan saw this unit as pending, but by the time this
            // batch actually ran, its on-disk content matched the already-
            // written live version again (e.g. a revert) — a race, not an
            // error. Nothing to stage.
            (false, "current") => {
                tracing::warn!(
                    unit = %u.name,
                    version = outcome.version,
                    "planned as pending, but on-disk content now matches the \
                     live version — nothing to stage (race)"
                );
            }
            // Not reachable today (`snapshot_create_detailed` only returns
            // `minted: false` for created/staged/current) — staged
            // defensively rather than silently dropping the unit if that
            // contract ever grows another status.
            (false, other) => {
                tracing::warn!(
                    unit = %u.name,
                    status = other,
                    "unminted snapshot with an unexpected status — staging anyway"
                );
                stage(&u.name, outcome.snapshot_id)?;
                units_staged += 1;
            }
        }
    }
    if !to_stage.is_empty() {
        let outcomes = crate::staging::jobs::stage_many(
            conn,
            paths,
            config,
            &to_stage,
            config.staging.jobs,
            assume_yes,
            &mut std::io::stderr(),
            &crate::progress::stderr_println,
        )?;
        crate::staging::jobs::first_failure(outcomes)?;
    }

    Ok(units_staged)
}

/// The release step after every copy of the batch is sealed and confirmed:
/// post_seal's release over every unit the last copy's tape took
/// ([`crate::staging::post_seal::release_units_written_to`], the scope
/// `volume write` releases by; finding W8, ADR-0012 item 347 Q25), each unit
/// on its own against its copy floor (ADR-0012 item 217). The write carried
/// every staged set (`StagedScope::Every`), so a unit staged outside this
/// batch that the tape took is judged too, and released once it meets its
/// floor; a unit the tape did not take is never looked at, and a short one
/// keeps its staging (#229, #248).
///
/// Its failure is a warning instead of an error (ADR-0012 2026-10-07 item
/// 33). The copies stand, so a catalog error here must not make `collection
/// run` exit 2; the warning names the step and `tapectl stage clean`, which
/// releases what this did not (it retains, per unit, whatever is still below
/// its policy, as this release would have).
///
/// The whole outcome comes back, the per-slice release of the sets that hold
/// a range included (1.7.0, #478; ADR-0012 item 129), so `collection run`
/// reports it as `stage clean` does.
fn release_after_copies(
    conn: &Connection,
    config: &Config,
    copy_labels: &[String],
) -> (ReleaseOutcome, Option<String>) {
    let volume = copy_labels.last().map(String::as_str).unwrap_or("?");
    let nothing = || ReleaseOutcome {
        cleaned: None,
        released_units: Vec::new(),
        under_copied: Vec::new(),
        slices: CleanReport::default(),
    };
    match crate::staging::post_seal::release_units_written_to(
        conn,
        config,
        volume,
        crate::staging::release::Hold::CopyFloor,
    ) {
        Ok(released) => (released.unwrap_or_else(nothing), None),
        Err(e) => {
            let warning = crate::error::unfinished_after_seal(
                volume,
                "releasing the batch's staging",
                &e,
                Some("tapectl stage clean"),
            );
            (nothing(), Some(warning))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::selector::PendingUnit;

    /// This batch's own unit ids, in `batch.units` order.
    fn batch_unit_ids(conn: &Connection, batch: &Batch) -> Result<Vec<i64>> {
        batch
            .units
            .iter()
            .map(|u| {
                Ok(crate::db::queries::get_unit_by_name(conn, &u.name)?
                    .expect("the batch's unit is in the catalog")
                    .id)
            })
            .collect()
    }

    /// What [`release_after_copies`] released after a copy on `label`, with
    /// no warning.
    fn released_after(conn: &Connection, config: &Config, label: &str) -> ReleaseOutcome {
        let (released, warning) = release_after_copies(conn, config, &[label.to_string()]);
        assert_eq!(warning, None);
        released
    }

    /// The batch's units judged against their own `min_copies` — the shared
    /// derivation ([`crate::staging::release::under_copied_units`]) over the
    /// batch's unit ids, the gate the release asks of each unit.
    fn under_copied_units(
        conn: &Connection,
        config: &Config,
        batch: &Batch,
    ) -> Result<Vec<CopyProgress>> {
        let unit_ids = batch_unit_ids(conn, batch)?;
        crate::staging::release::under_copied_units(conn, config, &unit_ids)
    }

    /// ADR-0012 2026-10-07 item 33: a catalog error releasing staging after
    /// the copies are sealed comes back as a warning naming the step and
    /// `tapectl stage clean`, not as an error — here the catalog has no
    /// `writes` table, so the release's first query fails.
    #[test]
    fn a_failed_release_after_the_copies_is_a_warning() {
        let conn = Connection::open_in_memory().unwrap();
        let (released, warning) =
            release_after_copies(&conn, &Config::default(), &["L6-0007".to_string()]);
        assert!(released.cleaned.is_none() && released.under_copied.is_empty());
        assert!(released.slices.slices_released.is_empty() && released.slices.stranded.is_empty());
        let warning = warning.expect("the failure is reported as a warning");
        assert!(
            warning.starts_with(
                "warning: volume \"L6-0007\" is sealed and confirmed and counts as a copy, but \
                 releasing the batch's staging did not finish: "
            ),
            "{warning}"
        );
        assert!(warning.contains("no such table"), "the cause: {warning}");
        assert!(
            warning.ends_with("To finish it: tapectl stage clean"),
            "{warning}"
        );
    }

    /// ADR-0012 2026-10-07 item 31: which copies of a run get the full
    /// readback. `--full-confirm-first` reads the first only, the one-copy
    /// readback item 2 recommends; `--full-confirm` every one; neither, none.
    #[test]
    fn full_confirm_first_reads_back_only_the_first_copy() {
        let full = |c: RunConfirm| (0..3).map(|i| c.full_for_copy(i)).collect::<Vec<_>>();
        assert_eq!(full(RunConfirm::Quick), [false, false, false]);
        assert_eq!(full(RunConfirm::FullEvery), [true, true, true]);
        assert_eq!(full(RunConfirm::FullFirst), [true, false, false]);
    }

    /// The write loop asks [`RunConfirm::full_for_copy`] for each copy by
    /// its index, rather than handing one flag to every copy.
    #[test]
    fn execute_batch_asks_the_confirm_choice_per_copy() {
        const SRC: &str = include_str!("batch.rs");
        let f = "pub fn execute_batch_rounds(";
        let start = SRC.find(f).unwrap();
        let end = SRC[start..].find("\n}\n").unwrap() + start;
        let body = &SRC[start..end];
        assert!(
            !body[f.len()..].contains("\nfn ") && !body[f.len()..].contains("\npub fn "),
            "body extraction overran into another function"
        );
        assert!(body.contains("confirm.full_for_copy(copy)"), "{body}");
    }
    use crate::config::Config;
    use crate::db;
    use rusqlite::params;

    /// Seeds one active unit with exactly one `completed` write on a
    /// `sealed` volume — the DB state left behind right after
    /// `execute_batch`'s write loop lands a single copy (`volume::session`
    /// promotes the just-written snapshot to `'current'` and its volume to
    /// `'sealed'` at seal/confirm). Returns the unit's row id (unused by
    /// callers today, kept for a future test that wants it).
    fn seed_unit_with_one_completed_copy(conn: &Connection, unit_name: &str) -> i64 {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status) \
             VALUES (?1, ?1, (SELECT id FROM tenants WHERE name = 'media'), 'mtime_size', 1, 'active')",
            params![unit_name],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size) \
             VALUES (?1, 1, 'current', '/tmp', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status) \
             VALUES (?1, 'lto', 'p', 10485760, 'sealed')",
            params![format!("V-{unit_name}")],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status) \
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, volume_id],
        )
        .unwrap();
        unit_id
    }

    /// A collection with no snapshot hook: `execute_batch` reads its units
    /// where they live, as it did before the hook existed.
    fn no_hook_lib() -> CollectionConfig {
        toml::from_str("name = 'testlib'\nroot = '/nonexistent-root'\ntenant = 'alice'\n").unwrap()
    }

    fn one_unit_batch(name: &str) -> Batch {
        Batch {
            units: vec![PendingUnit {
                name: name.into(),
                size_bytes: 10,
            }],
            total_bytes: 10,
            padded_bytes: 10,
        }
    }

    /// Issue #229, change 7: a collection whose units resolve `min_copies =
    /// 1` (the config default) must still read as fully covered by the ONE
    /// copy `execute_batch` just wrote — this is the existing, correct
    /// behaviour the fix below must not break.
    #[test]
    fn under_copied_units_is_empty_when_min_copies_one_is_already_met() {
        let conn = db::open_memory().unwrap();
        seed_unit_with_one_completed_copy(&conn, "testlib/alpha");

        let mut config = Config::default();
        config.defaults.min_copies = 1;

        let batch = one_unit_batch("testlib/alpha");

        let under = under_copied_units(&conn, &config, &batch).unwrap();
        assert!(
            under.is_empty(),
            "one completed copy must satisfy min_copies=1: {under:?}"
        );
    }

    /// Issue #229's second half (the pre-existing defect the ruling
    /// exposed): a unit whose resolved `min_copies` is 2 is NOT satisfied
    /// by the one copy `execute_batch` just wrote. Before this fix,
    /// `execute_batch` called `clean_staging(force = false)`
    /// unconditionally right after that same single write, and the
    /// non-force guard passed vacuously (exactly one `writes` row, and it
    /// is `'completed'`) — so the staged bytes were released regardless of
    /// policy.
    #[test]
    fn under_copied_units_reports_progress_when_min_copies_two_is_not_yet_met() {
        let conn = db::open_memory().unwrap();
        seed_unit_with_one_completed_copy(&conn, "testlib/alpha");

        let mut config = Config::default();
        config.defaults.min_copies = 2;

        let batch = one_unit_batch("testlib/alpha");

        let under = under_copied_units(&conn, &config, &batch).unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!(under[0].unit_name, "testlib/alpha");
        assert_eq!(under[0].copies, 1);
        assert_eq!(under[0].min_copies, 2);
    }

    /// ADR-0012 2026-10-12 item 43: the release gate asks the floor
    /// `stage clean` retains by, the one tape-only rule's. One copy meets
    /// `min_copies = 1` for an active unit (the positive control); tape-only
    /// at 3x it needs 3.
    #[test]
    fn under_copied_units_takes_the_tape_only_multiplier() {
        let conn = db::open_memory().unwrap();
        seed_unit_with_one_completed_copy(&conn, "testlib/alpha");
        let mut config = Config::default();
        config.defaults.min_copies = 1;
        config.compaction.tape_only_safety_multiplier = 3;
        let batch = one_unit_batch("testlib/alpha");

        assert!(under_copied_units(&conn, &config, &batch)
            .unwrap()
            .is_empty());

        conn.execute("UPDATE units SET status = 'tape_only'", [])
            .unwrap();
        let under = under_copied_units(&conn, &config, &batch).unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!((under[0].copies, under[0].min_copies), (1, 3));
    }

    /// Like [`seed_unit_with_one_completed_copy`], but also creates a real
    /// staged `.age` file on disk with a `stage_slices` row pointing at it
    /// — what `clean_staging` actually reads and unlinks. Returns `(conn,
    /// stage_set_id, staged_file_path, TempDir guard)`; the guard must
    /// outlive the assertions or the directory is removed early.
    fn seed_unit_with_one_completed_copy_and_staged_file(
        unit_name: &str,
    ) -> (Connection, i64, std::path::PathBuf, tempfile::TempDir) {
        let conn = db::open_memory().unwrap();
        seed_unit_with_one_completed_copy(&conn, unit_name);
        let stage_set_id: i64 = conn
            .query_row("SELECT id FROM stage_sets", [], |r| r.get(0))
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slice_1.age");
        std::fs::write(&path, b"staged slice bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 19, 19, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_id, path.to_string_lossy()],
        )
        .unwrap();

        (conn, stage_set_id, path, dir)
    }

    fn config_with_staging_dir(dir: &std::path::Path, min_copies: i32) -> Config {
        let mut config = Config {
            staging: crate::config::StagingConfig {
                directory: dir.to_string_lossy().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        config.defaults.min_copies = min_copies;
        config
    }

    /// Issue #229, change 6: the recipe the refusal message now names
    /// (swap cartridges, then `tapectl volume write <label2>`) is verified
    /// END TO END here, not reasoned about. This calls [`release_after_copies`]
    /// directly — the ONE place `execute_batch`'s own release/scope decision
    /// now lives (issue #284) — rather than hand-copying its body, and then
    /// checks the two facts a second `volume write` actually depends on:
    /// `stage_sets.status` is still `'staged'` (the exact precondition
    /// `find_staged_data`'s `WHERE ss.status = 'staged'`,
    /// `src/volume/write.rs`, requires), and the physical `.age` file
    /// `stage_slices.staging_path` points at is still on disk. Before issue
    /// #229's fix, `execute_batch` called `clean_staging(force = false)`
    /// unconditionally right after the single write this batch just did,
    /// and the non-force guard passed vacuously (one `writes` row,
    /// `'completed'`) — see
    /// `staging::clean::tests::default_guard_cleans_when_the_only_planned_copy_completed`
    /// for that same guard pinned green on exactly this shape.
    #[test]
    fn release_gate_retains_staged_bytes_when_a_unit_is_still_under_copied() {
        let (conn, stage_set_id, staged_file, dir_guard) =
            seed_unit_with_one_completed_copy_and_staged_file("testlib/alpha");
        let config = config_with_staging_dir(dir_guard.path(), 2);

        let ReleaseOutcome {
            cleaned,
            under_copied,
            ..
        } = released_after(&conn, &config, "V-testlib/alpha");
        assert_eq!(under_copied.len(), 1, "{under_copied:?}");
        assert!(
            cleaned.is_none(),
            "must not release while a unit is still under-copied"
        );

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "staged",
            "a still-under-copied unit's stage_set must stay 'staged' so a second \
             `tapectl volume write <label2>` can find it"
        );
        assert!(
            staged_file.exists(),
            "the staged .age file must survive on disk for a second copy to consume"
        );
    }

    /// Issue #229, change 7 — the negative control for the test above: a
    /// collection whose units resolve `min_copies = 1` must still
    /// auto-release after its single copy, exactly as before this fix. This
    /// is the behaviour the retention gate above could most easily break.
    /// Calls [`release_after_copies`] directly (issue #284) — with only one
    /// unit in the whole database here, the #248 scoping cannot change the
    /// outcome, but the test now exercises the actual function
    /// `execute_batch` calls, not a hand-copied stand-in.
    #[test]
    fn release_gate_cleans_staged_bytes_when_min_copies_one_is_already_met() {
        let (conn, stage_set_id, staged_file, dir_guard) =
            seed_unit_with_one_completed_copy_and_staged_file("testlib/alpha");
        let config = config_with_staging_dir(dir_guard.path(), 1);

        let ReleaseOutcome {
            cleaned,
            under_copied,
            ..
        } = released_after(&conn, &config, "V-testlib/alpha");
        assert!(under_copied.is_empty(), "{under_copied:?}");
        assert!(
            cleaned.is_some(),
            "must release once every unit meets its own min_copies"
        );

        let status: String = conn
            .query_row(
                "SELECT status FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "cleaned",
            "min_copies=1 is already met by the one copy just written -- this must \
             still auto-release exactly as it did before issue #229"
        );
        assert!(
            !staged_file.exists(),
            "the staged .age file must be removed"
        );
    }

    /// Seeds one unit with `copies` distinct `completed` writes (each on its
    /// own `sealed` volume) and one real staged `.age` file physically
    /// inside `dir`, backed by a `stage_slices` row — the exact thing
    /// `clean_staging` reads and unlinks. Unlike
    /// [`seed_unit_with_one_completed_copy_and_staged_file`] (which always
    /// opens its own fresh `conn`), this takes an existing `conn`/tenant so
    /// TWO units can be seeded side by side in one database — required to
    /// reproduce issue #248, where the defect is specifically about a
    /// second unit OUTSIDE the batch under test. Every identifier that must
    /// be unique across two calls on the same `conn` (unit uuid/name, the
    /// staged file's name, volume labels) is namespaced by `unit_name`.
    /// Returns `(stage_set_id, staged_file_path)`.
    fn seed_unit_with_n_completed_copies_and_staged_file(
        conn: &Connection,
        tenant_id: i64,
        dir: &std::path::Path,
        unit_name: &str,
        copies: i64,
    ) -> (i64, std::path::PathBuf) {
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status) \
             VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
            params![unit_name, tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size) \
             VALUES (?1, 1, 'current', '/tmp', 1, 10)",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();

        let safe_name = unit_name.replace('/', "_");
        let staged_path = dir.join(format!("{safe_name}_slice_1.age"));
        std::fs::write(&staged_path, b"staged slice bytes").unwrap();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                        sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 19, 19, 'deadbeef', 'deadbeef', ?2)",
            params![stage_set_id, staged_path.to_string_lossy()],
        )
        .unwrap();

        for i in 0..copies {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status) \
                 VALUES (?1, 'lto', 'p', 10485760, 'sealed')",
                params![format!("V-{safe_name}-{i}")],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status) \
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, volume_id],
            )
            .unwrap();
        }

        (stage_set_id, staged_path)
    }

    /// Issue #248 — the negative control: the release is computed only over
    /// the units the tape just sealed took (`unit_ids_written_to`, finding
    /// W8), but an unscoped release call, `staging::clean::clean_staging(conn,
    /// config, false, CleanScope::Whole)`, has no unit predicate at all — it
    /// sweeps every eligible `'staged'` stage_set in the whole database. So
    /// a copy holding only a fully-covered unit could still discard a
    /// DIFFERENT batch's still-under-copied staged ciphertext, silently
    /// destroying the only cheap route to the copy that unit's own policy
    /// still requires.
    ///
    /// Fixture: one `conn`/`config` (both units resolve the SAME
    /// `min_copies = 2` off the config default — there is no per-unit
    /// override here) holding two units:
    /// - `testlib/alpha`, THE ONLY unit on the tape just sealed
    ///   (`V-testlib_alpha-1`): 2/2 completed copies — fully covered.
    /// - `testlib/beta`, NOT on that tape: 1/2 completed copies — still
    ///   under policy.
    ///
    /// Issue #284: this calls [`release_after_copies`], the function
    /// `execute_batch` releases through, rather than hand-copying its body;
    /// see `execute_batch_still_delegates_release_to_the_scoped_helper`
    /// below for the proof that `execute_batch` still calls it. Against an
    /// unscoped release, beta's staged file is deleted too — its lone write
    /// is `'completed'` and no other write references its stage_set, so the
    /// non-force guard passes vacuously, identical to the pre-#229 defect
    /// this module already pins, except now the "other planned copy still
    /// pending" is a DIFFERENT unit's rather than a second write on the same
    /// stage_set.
    #[test]
    fn release_gate_must_not_release_another_batchs_under_copied_unit() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();

        let dir_guard = tempfile::tempdir().unwrap();
        let config = config_with_staging_dir(dir_guard.path(), 2);

        // alpha: THE batch under test, 2/2 copies -- fully covered.
        let (_alpha_stage_set_id, alpha_staged_file) =
            seed_unit_with_n_completed_copies_and_staged_file(
                &conn,
                tenant_id,
                dir_guard.path(),
                "testlib/alpha",
                2,
            );

        // beta: a DIFFERENT batch's unit, 1/2 copies -- still under policy.
        // Deliberately never passed to `one_unit_batch` below, exactly as
        // it would not be if it belonged to some other batch entirely.
        let (_beta_stage_set_id, beta_staged_file) =
            seed_unit_with_n_completed_copies_and_staged_file(
                &conn,
                tenant_id,
                dir_guard.path(),
                "testlib/beta",
                1,
            );

        // The copy just sealed: alpha's second, on a tape beta is not on.
        let ReleaseOutcome {
            cleaned,
            under_copied,
            ..
        } = released_after(&conn, &config, "V-testlib_alpha-1");
        assert!(
            under_copied.is_empty(),
            "alpha alone must look fully covered to its own batch's gate: {under_copied:?}"
        );
        assert!(
            cleaned.is_some(),
            "alpha is fully covered and must release"
        );

        assert!(
            !alpha_staged_file.exists(),
            "alpha is fully covered and IS on this tape -- its staged bytes should be released"
        );
        assert!(
            beta_staged_file.exists(),
            "beta is NOT on this tape and is still under its own min_copies (1/2) -- \
             a release scoped to the tape's units must not touch beta's staged bytes (issue #248)"
        );
    }

    /// ADR-0012 item 217 (amending #440's all-or-nothing, which this test
    /// pinned until 1.9.0): two units in one batch, `alpha` covered (2/2)
    /// and `beta` short (1/2). `alpha` is released and named; `beta` keeps
    /// its staging and is named with its shortfall. On mhvtl the old rule
    /// wrote two covered units a third time behind one short unit.
    #[test]
    fn a_batch_with_one_short_unit_releases_its_covered_units() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('media', 0, 'active')",
            [],
        )
        .unwrap();
        let tenant_id = conn.last_insert_rowid();
        let dir_guard = tempfile::tempdir().unwrap();
        let config = config_with_staging_dir(dir_guard.path(), 2);
        let (alpha_set, alpha_file) = seed_unit_with_n_completed_copies_and_staged_file(
            &conn,
            tenant_id,
            dir_guard.path(),
            "testlib/alpha",
            2,
        );
        let (_, beta_file) = seed_unit_with_n_completed_copies_and_staged_file(
            &conn,
            tenant_id,
            dir_guard.path(),
            "testlib/beta",
            1,
        );
        // The copy just sealed carried both: alpha (now 3/2) beside beta.
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, (SELECT snapshot_id FROM stage_sets WHERE id = ?1),
                     (SELECT id FROM volumes WHERE label = 'V-testlib_beta-0'), 'completed')",
            params![alpha_set],
        )
        .unwrap();

        let ReleaseOutcome {
            cleaned,
            released_units,
            under_copied,
            ..
        } = released_after(&conn, &config, "V-testlib_beta-0");
        assert_eq!(cleaned.expect("alpha is covered").sets_cleaned, 1);
        assert_eq!(released_units, ["testlib/alpha"]);
        assert_eq!(under_copied.len(), 1, "{under_copied:?}");
        assert_eq!(
            (
                under_copied[0].unit_name.as_str(),
                under_copied[0].copies,
                under_copied[0].min_copies
            ),
            ("testlib/beta", 1, 2)
        );
        assert!(
            !alpha_file.exists(),
            "the covered unit does not wait for the short one"
        );
        assert!(
            beta_file.exists(),
            "the short unit keeps its staged bytes for the next copy"
        );
    }

    /// 1.7.0 (#478; ADR-0012 item 129): the batch's release carries the
    /// per-slice release of a set that spans cartridges through to `collection
    /// run`'s report. Copy target 1, a four-slice set whose first tape holds
    /// slices 1-2 as a `range` row: those two go, 3-4 are named short and
    /// stay staged, and none of it is counted in `cleaned` (nothing whole to
    /// judge, so `cleaned` is an empty release, not a retention).
    #[test]
    fn the_batch_release_carries_the_per_slice_release_of_a_span() {
        use crate::staging::release::fixtures::{range_on, staged_span, tenant, unit};
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_staging_dir(dir.path(), 1);
        let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
        let (s, files) = staged_span(&conn, alpha, 1, "staged", dir.path(), 4);
        range_on(&conn, &s, "V-T1", 1..=2);
        let (released, warning) = release_after_copies(&conn, &config, &["V-T1".into()]);
        assert_eq!(warning, None);
        assert!(released.under_copied.is_empty());
        assert_eq!(
            released
                .cleaned
                .expect("nothing whole to judge")
                .sets_cleaned,
            0
        );
        assert_eq!(
            released.slices.slices_released,
            vec![(s.stage_set_id, vec![1, 2])]
        );
        assert_eq!(
            released.slices.slices_short,
            vec![(s.stage_set_id, vec![3, 4])]
        );
        assert_eq!(
            files.iter().map(|f| f.exists()).collect::<Vec<_>>(),
            [false, false, true, true]
        );
    }

    /// Issue #284, P2: what the release tests above cannot prove — that
    /// [`execute_batch`] still actually calls [`release_after_copies`] for
    /// its release step, rather than an unscoped
    /// `clean_staging` call inlined back into it (which would leave every
    /// test above green while reintroducing exactly the #248 defect they
    /// exist to catch). Same source-scan shape as
    /// `src/volume/write.rs`'s `the_two_write_contacts_still_corroborate`
    /// and `volume_write_records_mam_facts_only_after_the_tape_side_
    /// refusals` (write.rs:8574, :8612) — a house pattern in this codebase
    /// for pinning an ordering/wiring property of a function that cannot be
    /// driven end-to-end without a tape drive, not an improvisation here.
    #[test]
    fn execute_batch_still_delegates_release_to_the_scoped_helper() {
        const SRC: &str = include_str!("batch.rs");
        let f = "pub fn execute_batch_rounds(";
        let start = SRC.find(f).unwrap_or_else(|| panic!("no fn {f}"));
        // Function bodies end at the first `\n}` in column 0.
        let end = SRC[start..].find("\n}\n").unwrap() + start;
        let body = &SRC[start..end];
        // Guard the FALSE PASS: if the `\n}\n` scan ever ran past the end of
        // `execute_batch`, `body` could pick up a sibling function's own
        // content and report a deleted call as present. Checked against
        // both `fn ` and `pub fn ` (unlike the write.rs precedent, the
        // functions immediately after `execute_batch` in this file --
        // `release_after_copies` and its neighbours --
        // are private, not `pub`).
        assert!(
            !body[f.len()..].contains("\nfn ") && !body[f.len()..].contains("\npub fn "),
            "body extraction overran into another function; fix this test's scan \
             before trusting its verdict"
        );
        // ADR-0012 2026-10-07 item 33: the release goes through
        // `release_after_copies`, which turns a failure into a warning, and
        // that calls post_seal's release over the units the tape took, the
        // scope `volume write` releases by (issue #440, finding W8).
        assert!(
            body.contains("release_after_copies(")
                && SRC.contains("crate::staging::post_seal::release_units_written_to("),
            "execute_batch no longer delegates its release step to post_seal \
             -- the #248 scope decision must live in exactly one place (issue #284)"
        );
        assert!(
            !body.contains("release_units_written_to(") && !body.contains("release_if_covered"),
            "called past the warning path"
        );
        assert!(
            !body.contains("CleanScope::"),
            "execute_batch references CleanScope directly -- an unscoped clean_staging \
             call has been inlined back into it, bypassing release_after_copies's own \
             scoping (issue #248/#284)"
        );
    }

    // ── issue #354 (b): the global --yes reaches the staging-space question ──

    /// A real, stageable unit `unit1` (source on disk, tenant, escrow
    /// recipient) with compression on, staging reported as 1 KiB free —
    /// so `stage_create` asks about staging space before it reads the
    /// source — and one `sealed` destination, which `volume_write` refuses
    /// as not a write target before it resolves a backend or touches a
    /// device (ADR-0012). Returns the tempdir guard and a device path inside
    /// it that does not exist.
    fn stageable_batch_fixture() -> (Connection, TapectlPaths, Config, tempfile::TempDir, String) {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        let conn = db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('escrow-holder', 0, 'active')",
            [],
        )
        .unwrap();
        let holder = conn.last_insert_rowid();
        let kp = crate::crypto::keys::generate_keypair();
        crate::db::queries::insert_escrow_key(
            &conn,
            holder,
            "test-escrow",
            &kp.fingerprint,
            &kp.public_key,
            None,
        )
        .unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let mut config = config_with_staging_dir(&staging, 1);
        config.defaults.compression = "gzip".to_string();

        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f.txt"), b"collection batch content").unwrap();
        crate::unit::init_unit(
            &conn,
            &paths,
            src.to_str().unwrap(),
            "alice",
            Some("unit1"),
            &[],
            None,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, capacity_bytes, status) \
             VALUES ('VOL-B', 'lto', 'lto0', 10485760, 'sealed')",
            [],
        )
        .unwrap();
        let device = tmp
            .path()
            .join("no-such-tape")
            .to_string_lossy()
            .into_owned();
        (conn, paths, config, tmp, device)
    }

    fn stage_set_statuses(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT status FROM stage_sets ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// Issue #368: with `[staging] jobs = 2`, `collection run` stages the
    /// batch's units two at a time, and each is staged exactly as one at a
    /// time would stage it.
    #[test]
    fn execute_batch_stages_jobs_units_at_once() {
        let (conn, paths, mut config, tmp, device) = stageable_batch_fixture();
        // A second unit, beside `unit1`; both large enough to overlap.
        let src2 = tmp.path().join("src2");
        std::fs::create_dir_all(&src2).unwrap();
        for (dir, n) in [(tmp.path().join("src"), 6), (src2.clone(), 6)] {
            for f in 0..n {
                let data: Vec<u8> = (0..400_000usize)
                    .map(|j| ((j * 7 + f) % 251) as u8)
                    .collect();
                std::fs::write(dir.join(format!("big{f}.bin")), data).unwrap();
            }
        }
        crate::unit::init_unit(
            &conn,
            &paths,
            src2.to_str().unwrap(),
            "alice",
            Some("unit2"),
            &[],
            None,
        )
        .unwrap();
        config.staging.jobs = 2;
        config.defaults.compression = "none".to_string();
        crate::staging::jobs::MEMORY_OVERRIDE.with(|m| m.set(Some(1 << 40)));
        let batch = Batch {
            units: ["unit1", "unit2"]
                .iter()
                .map(|n| PendingUnit {
                    name: (*n).into(),
                    size_bytes: 10,
                })
                .collect(),
            total_bytes: 20,
            padded_bytes: 20,
        };
        let err = execute_batch(
            &conn,
            &paths,
            &config,
            &no_hook_lib(),
            &batch,
            &["VOL-B".to_string()],
            &device,
            512 * 1024,
            false,
            RunConfirm::Quick,
            true,
        )
        .expect_err("the sealed destination is not a write target");
        assert!(
            matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
            "both units staged, then the write: {err}"
        );
        assert_eq!(
            stage_set_statuses(&conn),
            vec!["staged".to_string(), "staged".to_string()]
        );
        assert_eq!(
            crate::staging::jobs::in_flight::most(
                &crate::staging::lock::db_file_of(&conn).unwrap()
            ),
            2,
            "the two units were staged at once"
        );
    }

    /// Issue #354 (b): `execute_batch` carries the global `--yes` to
    /// `stage_create` for a freshly minted version (the `(true, _)` arm).
    /// It gets past the staging question — the unit is staged — and stops
    /// at the sealed destination, before any device.
    #[test]
    fn execute_batch_carries_yes_to_the_staging_space_question_for_a_new_version() {
        let (conn, paths, config, _tmp, device) = stageable_batch_fixture();
        let _free = crate::staging::FreeSpaceOverride::set(1024);

        let err = execute_batch(
            &conn,
            &paths,
            &config,
            &no_hook_lib(),
            &one_unit_batch("unit1"),
            &["VOL-B".to_string()],
            &device,
            512 * 1024,
            false,
            RunConfirm::Quick,
            true,
        )
        .expect_err("the sealed destination is not a write target");
        assert!(
            matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
            "--yes answered the staging question, so the batch reached the write: {err}"
        );
        assert_eq!(stage_set_statuses(&conn), vec!["staged".to_string()]);
    }

    /// Issue #354 (b), the `(false, "created")` arm: without `--yes` a
    /// non-interactive batch is refused at the staging question, leaving
    /// its version `created` and unstaged; re-run with `--yes`, the same
    /// version is staged. (`cfg(test)` makes stdin a non-terminal.)
    #[test]
    fn execute_batch_carries_yes_to_the_staging_space_question_for_an_unstaged_version() {
        let (conn, paths, config, _tmp, device) = stageable_batch_fixture();
        let _free = crate::staging::FreeSpaceOverride::set(1024);
        let batch = one_unit_batch("unit1");
        let labels = ["VOL-B".to_string()];

        let err = execute_batch(
            &conn,
            &paths,
            &config,
            &no_hook_lib(),
            &batch,
            &labels,
            &device,
            512 * 1024,
            false,
            RunConfirm::Quick,
            false,
        )
        .expect_err("no terminal and no --yes: a stage that may not fit is refused");
        let msg = err.to_string();
        assert!(
            msg.contains("stage unit \"unit1\" refused: non-interactive session")
                && msg.contains("re-run with --yes"),
            "the staging-space consent refusal: {msg}"
        );
        assert!(stage_set_statuses(&conn).is_empty(), "nothing staged");
        let status: String = conn
            .query_row("SELECT status FROM snapshots", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            status, "created",
            "fixture: the second run takes the unstaged arm"
        );

        let err = execute_batch(
            &conn,
            &paths,
            &config,
            &no_hook_lib(),
            &batch,
            &labels,
            &device,
            512 * 1024,
            false,
            RunConfirm::Quick,
            true,
        )
        .expect_err("the sealed destination is not a write target");
        assert!(
            matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
            "--yes answered the staging question, so the batch reached the write: {err}"
        );
        assert_eq!(stage_set_statuses(&conn), vec!["staged".to_string()]);
    }

    // ── ADR-0012 2026-10-16 item 75 (#455): the per-collection snapshot hook ──

    /// The hook's world: `stageable_batch_fixture`'s tenants, escrow and
    /// staging directory, plus a collection root `root/` holding the units
    /// `alpha` (two files, one in a subfolder) and `beta`, and a separate
    /// directory `snaps/` for the snapshot a fake `snapshot_command` makes —
    /// never under the root and never under staging.
    struct HookWorld {
        conn: Connection,
        paths: TapectlPaths,
        config: Config,
        tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        snaps: tempfile::TempDir,
    }

    impl HookWorld {
        fn new() -> Self {
            let (conn, paths, config, tmp, _device) = stageable_batch_fixture();
            let root = tmp.path().join("root");
            for (unit, files) in [
                (
                    "alpha",
                    &[("f.txt", "alpha original"), ("sub/g.txt", "alpha nested")][..],
                ),
                ("beta", &[("f.txt", "beta original")][..]),
            ] {
                for (name, text) in files {
                    let path = root.join(unit).join(name);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, text).unwrap();
                }
                crate::unit::init_unit(
                    &conn,
                    &paths,
                    root.join(unit).to_str().unwrap(),
                    "alice",
                    Some(unit),
                    &[],
                    None,
                )
                .unwrap();
            }
            let root = std::fs::canonicalize(root).unwrap();
            Self {
                conn,
                paths,
                config,
                tmp,
                root,
                snaps: tempfile::TempDir::new().unwrap(),
            }
        }

        /// Where the fake snapshot command puts its copy.
        fn copy(&self) -> std::path::PathBuf {
            self.snaps.path().join("copy")
        }

        /// A collection over the root. `then` runs after the copy is made
        /// and before the path is printed (a live-source change, a damaged
        /// copy); `release` is the `release_command`, if any.
        fn lib(&self, then: &str, release: Option<&str>) -> CollectionConfig {
            let copy = self.copy();
            let mut lib = no_hook_lib();
            lib.name = "coll".into();
            lib.root = self.root.to_string_lossy().into_owned();
            lib.snapshot_command = Some(format!(
                "rm -rf '{c}' && cp -a \"$TAPECTL_COLLECTION_ROOT\" '{c}' && {then} printf '%s\\n' '{c}'",
                c = copy.display()
            ));
            lib.release_command = release.map(str::to_string);
            lib
        }

        /// The `release_command` that appends one line to `releases.log`.
        fn recording_release(&self) -> (String, std::path::PathBuf) {
            let log = self.snaps.path().join("releases.log");
            (
                format!(
                    "printf '%s|%s|%s\\n' \"$TAPECTL_COLLECTION\" \"$TAPECTL_COLLECTION_ROOT\" \
                     \"$TAPECTL_SNAPSHOT_PATH\" >> '{}'",
                    log.display()
                ),
                log,
            )
        }

        fn batch(&self) -> Batch {
            Batch {
                units: ["alpha", "beta"]
                    .iter()
                    .map(|n| PendingUnit {
                        name: (*n).into(),
                        size_bytes: 10,
                    })
                    .collect(),
                total_bytes: 20,
                padded_bytes: 20,
            }
        }

        fn stage(&self, lib: &CollectionConfig, assume_yes: bool) -> Result<StagedBatch> {
            stage_batch(
                &self.conn,
                &self.paths,
                &self.config,
                lib,
                &self.batch(),
                assume_yes,
            )
        }

        fn count(&self, table: &str) -> i64 {
            self.conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        }

        fn snapshot_id_of(&self, unit: &str) -> i64 {
            self.conn
                .query_row(
                    "SELECT s.id FROM snapshots s JOIN units u ON u.id = s.unit_id
                      WHERE u.name = ?1",
                    [unit],
                    |r| r.get(0),
                )
                .unwrap()
        }
    }

    fn sha256_of(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Acceptance (a): a living file changed AFTER the hook took its snapshot
    /// does not refuse the stage, and what is staged is the snapshot's
    /// content: the recorded sha256 is the original bytes', and the change
    /// (a different size) would have been refused had the live file been read.
    #[test]
    fn a_live_file_changed_after_the_snapshot_does_not_refuse_the_stage() {
        let w = HookWorld::new();
        let lib = w.lib(
            "echo 'changed after the snapshot was taken, and longer' > \
             \"$TAPECTL_COLLECTION_ROOT/alpha/f.txt\" && \
             echo 'beta changed too, and longer' > \"$TAPECTL_COLLECTION_ROOT/beta/f.txt\" &&",
            None,
        );
        let staged = w.stage(&lib, true).expect("the snapshot is what is staged");
        assert_eq!(staged.units_staged, 2);
        assert_eq!(
            staged.snapshot_path.as_deref(),
            Some(std::fs::canonicalize(w.copy()).unwrap().to_str().unwrap())
        );
        assert_eq!(staged.release_warning, None);
        assert_eq!(
            stage_set_statuses(&w.conn),
            vec!["staged".to_string(), "staged".to_string()]
        );

        for (unit, original) in [("alpha", "alpha original"), ("beta", "beta original")] {
            let live = std::fs::read(w.root.join(unit).join("f.txt")).unwrap();
            assert_ne!(
                live,
                original.as_bytes(),
                "fixture: the live file did change"
            );
            let recorded =
                crate::db::files::fixture::sha256(&w.conn, w.snapshot_id_of(unit), "f.txt");
            assert_eq!(
                recorded,
                Some(sha256_of(original.as_bytes())),
                "{unit}: the staged bytes are the snapshot's"
            );
            assert_ne!(recorded, Some(sha256_of(&live)));
        }
    }

    /// The control for the test above: with no snapshot, the same change
    /// between snapshot and stage is refused as DIRTY. The change is real; it
    /// is the hook that made it irrelevant.
    #[test]
    fn without_a_snapshot_the_same_change_refuses_the_stage() {
        let w = HookWorld::new();
        let id = crate::staging::snapshot_create(&w.conn, "alpha", &w.config).unwrap();
        std::fs::write(
            w.root.join("alpha/f.txt"),
            "changed after the snapshot was taken, and longer",
        )
        .unwrap();
        let err = crate::staging::stage_create(&w.conn, &w.paths, &w.config, id, true)
            .expect_err("a live file at another size is refused");
        assert!(err.to_string().contains("DIRTY"), "{err}");
    }

    /// Acceptance (b): every path the run RECORDS is the unit's real one. The
    /// unit's path, the snapshot's source path, the file list's relative
    /// paths, `stage_sets.tar_command` (MANIFEST.toml carries it to tape),
    /// the file table and the stage report never name the snapshot's
    /// directory. tar's own report keeps the folder it ran in, and does: that
    /// is the one place the operator can see what tar read.
    #[test]
    fn every_recorded_path_stays_the_units_real_one() {
        let w = HookWorld::new();
        let lib = w.lib("", None);
        w.stage(&lib, true).unwrap();
        let snapshot_dir = std::fs::canonicalize(w.copy()).unwrap();
        let snapshot_dir = snapshot_dir.to_str().unwrap();

        for unit in ["alpha", "beta"] {
            let live = w.root.join(unit).to_string_lossy().into_owned();
            let current: String = w
                .conn
                .query_row(
                    "SELECT current_path FROM units WHERE name = ?1",
                    [unit],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(current, live);
            let (source, tar_command, stage_set_id): (String, String, i64) = w
                .conn
                .query_row(
                    "SELECT s.source_path, ss.tar_command, ss.id FROM snapshots s
                       JOIN units u ON u.id = s.unit_id
                       JOIN stage_sets ss ON ss.snapshot_id = s.id
                      WHERE u.name = ?1",
                    [unit],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(source, live, "{unit}: snapshots.source_path");
            assert!(
                tar_command.contains("\"--create\""),
                "{unit}: positive control: {tar_command}"
            );
            assert!(
                !tar_command.contains(snapshot_dir) && !tar_command.contains(&live),
                "{unit}: tar_command names no folder: {tar_command}"
            );
            for row in crate::db::stage_files::load(&w.conn, stage_set_id).unwrap() {
                assert!(
                    !row.path.starts_with('/') && !row.path.contains(snapshot_dir),
                    "{unit}: a relative path in the file table: {}",
                    row.path
                );
            }
            let files = crate::db::files::fixture::non_dirs(&w.conn, w.snapshot_id_of(unit));
            assert!(!files.is_empty());
            for (path, _) in &files {
                assert!(
                    !path.starts_with('/') && !path.contains(snapshot_dir),
                    "{unit}: a relative path in the files table: {path}"
                );
            }
        }
        let alpha_files: Vec<String> =
            crate::db::files::fixture::non_dirs(&w.conn, w.snapshot_id_of("alpha"))
                .into_iter()
                .map(|(p, _)| p)
                .collect();
        assert!(
            alpha_files.contains(&"sub/g.txt".to_string()),
            "{alpha_files:?}"
        );

        let reports: Vec<_> = std::fs::read_dir(&w.paths.stage_reports_dir)
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(reports.len(), 2);
        assert!(
            reports.iter().all(|r| !r.contains(snapshot_dir)),
            "{reports:?}"
        );

        let ran: String = w
            .conn
            .query_row(
                "SELECT tar_command FROM tar_create_reports ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ran.contains(snapshot_dir), "tar's own record: {ran}");
    }

    /// Acceptance (c): `release_command` runs once the staging is over, with
    /// the collection's name, its (canonical) root and the snapshot's path in
    /// its environment, on success...
    #[test]
    fn the_release_command_runs_after_staging_with_the_snapshot_path() {
        let w = HookWorld::new();
        let (release, log) = w.recording_release();
        w.stage(&w.lib("", Some(&release)), true).unwrap();
        let lines = std::fs::read_to_string(&log).unwrap();
        let snapshot = std::fs::canonicalize(w.copy()).unwrap();
        assert_eq!(
            lines,
            format!("coll|{}|{}\n", w.root.display(), snapshot.display())
        );
    }

    /// W4 (ADR-0012 item 347, Q19): a run takes ONE snapshot, holds it
    /// across its rounds (item 289) and releases it after the last, before
    /// any tape is written. The batch is `alpha`; the round stages `beta`
    /// from the same snapshot. A round that fails still releases the one
    /// snapshot, once: here the round's unit is not in the catalog.
    #[test]
    fn a_run_takes_one_snapshot_for_all_its_rounds() {
        /// A drive whose writes do nothing: the staging is what is tested.
        struct NoTape;
        impl RunDrive for NoTape {
            fn init(&self, _: &str) -> Result<crate::volume::write::Initialized> {
                unreachable!("no --init here")
            }
            fn write(&self, _: &str, _: bool, _: crate::volume::write::WriteScope) -> Result<()> {
                Ok(())
            }
        }
        let lines = |path: &std::path::Path| {
            std::fs::read_to_string(path)
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        for (following, rounds_ok) in [("beta", true), ("ghost", false)] {
            let w = HookWorld::new();
            let taken = w.snaps.path().join("taken.log");
            let (release, releases) = w.recording_release();
            let lib = w.lib(
                &format!("echo taken >> '{}' &&", taken.display()),
                Some(&release),
            );
            let after = [PendingUnit {
                name: following.into(),
                size_bytes: 10,
            }];
            let ran = execute_batch_rounds(
                &w.conn,
                &w.paths,
                &w.config,
                &lib,
                &one_unit_batch("alpha"),
                &["V-ROUNDS".to_string()],
                &NoTape,
                RunConfirm::Quick,
                None,
                true,
                Some(Rounds {
                    room: BatchRoom {
                        fill: 1 << 40,
                        bound: None,
                    },
                    following: &after,
                }),
            );
            match ran {
                Ok(report) => {
                    assert!(rounds_ok);
                    assert_eq!(report.rounds_staged, ["beta"]);
                    assert_eq!(report.units_staged, 2);
                }
                Err(e) => assert!(!rounds_ok, "{e}"),
            }
            assert_eq!(lines(&taken), 1, "{following:?}: one snapshot per run");
            assert_eq!(lines(&releases), 1, "{following:?}: released once");
        }
    }

    /// ...and when the stage is refused (here at the staging-space question,
    /// which a non-interactive run without `--yes` cannot answer, after the
    /// snapshot was taken and the version minted), or a unit's folder is not
    /// in the snapshot. The error is the stage's own and the release still
    /// ran.
    #[test]
    fn the_release_command_runs_when_the_stage_is_refused() {
        let w = HookWorld::new();
        let (release, log) = w.recording_release();
        let _free = crate::staging::FreeSpaceOverride::set(1024);
        let err = w
            .stage(&w.lib("", Some(&release)), false)
            .expect_err("no terminal and no --yes: a stage that may not fit is refused");
        assert!(err.to_string().contains("non-interactive session"), "{err}");
        assert_eq!(w.count("stage_sets"), 0, "nothing staged");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);

        let w = HookWorld::new();
        let (release, log) = w.recording_release();
        // A copy that lost a unit's folder, so the stage of `beta` finds none.
        let mut lib = w.lib("", Some(&release));
        lib.snapshot_command = Some(format!(
            "rm -rf '{c}' && cp -a \"$TAPECTL_COLLECTION_ROOT\" '{c}' && \
             rm -rf '{c}/beta' && printf '%s\\n' '{c}'",
            c = w.copy().display()
        ));
        let err = w
            .stage(&lib, true)
            .expect_err("beta has no folder in the snapshot");
        assert!(
            err.to_string().contains("unit \"beta\"")
                && err.to_string().contains("has no folder in the snapshot"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    /// A `release_command` that fails is a warning, not an error: the units
    /// are staged, the warning names the command, its exit status and stderr,
    /// and where the snapshot is.
    #[test]
    fn a_failing_release_command_is_a_warning() {
        let w = HookWorld::new();
        let staged = w
            .stage(&w.lib("", Some("echo 'zfs busy' >&2; exit 3")), true)
            .expect("the staged work stands");
        assert_eq!(staged.units_staged, 2);
        let warning = staged.release_warning.expect("a warning");
        for part in [
            "release_command",
            "exit status: 3",
            "zfs busy",
            "may still exist",
            w.copy().to_str().unwrap(),
        ] {
            assert!(warning.contains(part), "{part}: {warning}");
        }
        assert_eq!(w.count("stage_sets"), 2);
    }

    /// Acceptance (d): each way a `snapshot_command` can fail refuses the run
    /// before any unit is read: the error names the command and what it said,
    /// no snapshot is minted, nothing is staged, staging is untouched, and the
    /// `release_command` is not run (nothing was taken to release).
    #[test]
    fn a_failing_snapshot_command_refuses_before_any_unit_is_read() {
        let w = HookWorld::new();
        let (release, log) = w.recording_release();
        let file = w.snaps.path().join("a-file");
        std::fs::write(&file, "x").unwrap();
        let cases: Vec<(&str, String, Vec<String>)> = vec![
            (
                "non-zero exit",
                "echo 'lvcreate: no space left in the volume group' >&2; exit 5".into(),
                vec![
                    "exit status: 5".into(),
                    "lvcreate: no space left in the volume group".into(),
                ],
            ),
            (
                "no line",
                "true".into(),
                vec!["printed nothing on stdout".into()],
            ),
            (
                "two lines",
                "echo /one; echo /two".into(),
                vec!["printed 2 lines".into()],
            ),
            (
                "relative path",
                "echo snap/dir".into(),
                vec!["not an absolute path".into()],
            ),
            (
                "missing path",
                "echo /nonexistent/snapshot".into(),
                vec!["which cannot be read".into()],
            ),
            (
                "not a directory",
                format!("echo '{}'", file.display()),
                vec!["which is not a directory".into()],
            ),
            (
                "inside the live root",
                "echo \"$TAPECTL_COLLECTION_ROOT/alpha\"".into(),
                vec!["inside the live root".into()],
            ),
            (
                "the live root itself",
                "echo \"$TAPECTL_COLLECTION_ROOT\"".into(),
                vec!["inside the live root".into()],
            ),
        ];
        for (what, command, needles) in cases {
            let mut lib = w.lib("", Some(&release));
            lib.snapshot_command = Some(command.clone());
            let err = w.stage(&lib, true).expect_err(what).to_string();
            for needle in needles.iter().map(String::as_str).chain([
                "snapshot_command",
                command.as_str(),
                "nothing was snapshotted or staged",
            ]) {
                assert!(err.contains(needle), "{what}: {needle}: {err}");
            }
            assert_eq!(w.count("snapshots"), 0, "{what}: no unit was read");
            assert_eq!(w.count("stage_sets"), 0, "{what}");
            assert_eq!(
                std::fs::read_dir(&w.config.staging.directory)
                    .unwrap()
                    .count(),
                0,
                "{what}: staging untouched"
            );
            assert!(!log.exists(), "{what}: nothing taken, nothing released");
        }
    }

    /// Acceptance (e): a collection with no hook is staged exactly as before:
    /// each unit from where it lives, no snapshot path, no release.
    #[test]
    fn a_collection_without_a_hook_reads_its_units_where_they_live() {
        let w = HookWorld::new();
        let mut lib = no_hook_lib();
        lib.root = w.root.to_string_lossy().into_owned();
        let staged = w.stage(&lib, true).unwrap();
        assert_eq!(staged.units_staged, 2);
        assert_eq!(staged.snapshot_path, None);
        assert_eq!(staged.release_warning, None);
        assert_eq!(
            stage_set_statuses(&w.conn),
            vec!["staged".to_string(), "staged".to_string()]
        );
        let ran: String = w
            .conn
            .query_row(
                "SELECT tar_command FROM tar_create_reports ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ran.contains(&w.root.to_string_lossy().to_string()), "{ran}");
        assert!(!w.snaps.path().join("copy").exists());
    }

    /// `[staging] jobs` above 1 stages the units on worker threads; the
    /// snapshot reaches them (each job carries its view), or the changed live
    /// files would be refused there.
    #[test]
    fn units_staged_in_parallel_still_read_the_snapshot() {
        let mut w = HookWorld::new();
        w.config.staging.jobs = 2;
        crate::staging::jobs::MEMORY_OVERRIDE.with(|m| m.set(Some(1 << 40)));
        let lib = w.lib(
            "echo 'changed after the snapshot was taken, and longer' > \
             \"$TAPECTL_COLLECTION_ROOT/alpha/f.txt\" &&",
            None,
        );
        let staged = w.stage(&lib, true).expect("both read the snapshot");
        assert_eq!(staged.units_staged, 2);
        assert_eq!(
            crate::db::files::fixture::sha256(&w.conn, w.snapshot_id_of("alpha"), "f.txt"),
            Some(sha256_of(b"alpha original"))
        );
        let _ = &w.tmp;
    }
}
