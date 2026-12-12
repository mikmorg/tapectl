//! What follows a seal (ADR-0012 items 33, 150, 154, 215, 217; item 343
//! candidate 6): the move asked for, then the staging release, judged where
//! the tape now sits. Never prints; never fails its caller.

use rusqlite::Connection;

use crate::config::Config;

/// What `volume write` / `volume resume` did about staging once the copy
/// was sealed and confirmed (issue #440; per unit since ADR-0012 item 217).
#[derive(Debug)]
pub enum StagingRelease {
    /// `--keep-staging`: nothing was looked at, nothing released.
    Kept,
    /// Every unit written now meets its copy floor (and, under
    /// `--keep-staging-for-locations`, every per-location target): the
    /// report of the release (which may count zero sets when none was
    /// eligible), the per-slice release of the sets that hold a range
    /// absorbed into it (#478: `slices_released`, `slices_short`).
    Released(crate::staging::clean::CleanReport),
    /// At least one unit written is still short: its staging was kept, and
    /// `units` are the units that keep theirs, with why. Every other unit
    /// written was judged on its own (ADR-0012 item 217): `released` names
    /// those whose staging went, and `cleaned` is that release (`None` when
    /// no unit was covered). `slices` is the per-slice release of the stage
    /// sets that hold a range (#478, ADR-0012 item 129), made whatever the
    /// units judged whole did (X15): it may have released slices. `hold` is
    /// what the release waited for.
    Retained {
        units: Vec<crate::staging::release::CopyProgress>,
        slices: crate::staging::clean::CleanReport,
        released: Vec<String>,
        /// Boxed: two `CleanReport`s side by side would make every variant
        /// as large as this one.
        cleaned: Option<Box<crate::staging::clean::CleanReport>>,
        hold: crate::staging::release::Hold,
    },
    /// The volume has no unit with a completed write: nothing to judge.
    NothingWritten,
    /// The release failed after the copy stood (ADR-0012 2026-10-07 item
    /// 33): the warning to print. The write's exit status is unchanged.
    Failed(String),
}

impl StagingRelease {
    /// The release's verdict from [`crate::staging::release::release_if_covered_holding`]'s
    /// outcome under `hold`: [`StagingRelease::Released`] when no unit judged
    /// whole was kept, else [`StagingRelease::Retained`]. Shared by `volume
    /// write`, `volume resume` and `collection run`.
    pub(crate) fn of_outcome(
        o: crate::staging::release::ReleaseOutcome,
        hold: crate::staging::release::Hold,
    ) -> StagingRelease {
        if o.under_copied.is_empty() {
            // #478: the per-slice release is reported with the whole-set
            // one, never dropped (its stranded paths are the operator's only
            // notice of files no later `stage clean` can find, issue #108).
            let mut cleaned = o.cleaned.unwrap_or_default();
            cleaned.absorb(o.slices);
            StagingRelease::Released(cleaned)
        } else {
            StagingRelease::Retained {
                units: o.under_copied,
                slices: o.slices,
                released: o.released_units,
                cleaned: o.cleaned.map(Box::new),
                hold,
            }
        }
    }
}

/// What a write keeps of its staging once it is sealed and confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagingKeep {
    /// The default: each unit written is released once it meets its copy
    /// floor (ADR-0012 items 154 and 217).
    Release,
    /// `--keep-staging`: everything kept.
    All,
    /// `--keep-staging-for-locations` (#493, ADR-0012 item 154): each unit
    /// written is released once it also meets every per-location target, and
    /// until then keeps every slice of a set that spans cartridges.
    UntilEveryLocation,
}

/// `--keep-staging` as a flag: `true` keeps everything, `false` releases by
/// the default rule (`volume resume`, and every caller before #493).
impl From<bool> for StagingKeep {
    fn from(keep_staging: bool) -> Self {
        if keep_staging {
            StagingKeep::All
        } else {
            StagingKeep::Release
        }
    }
}

/// The release step of `volume write` / `volume resume`, run only after the
/// write returned `Ok` — sealed and confirmed, quick or full — and after the
/// tape was moved, if a move was asked: the per-location targets
/// `--keep-staging-for-locations` waits for count a tape where it now sits.
/// Per unit (ADR-0012 item 217). The rule is the one
/// `collection run` applies, through the same function
/// ([`crate::staging::release::release_if_covered`]), over the units the
/// volume now holds a completed write of. Never fails the write: an error
/// becomes [`StagingRelease::Failed`], the warning naming the step and
/// `tapectl stage clean`, which finishes it.
pub(crate) fn release_staging_after_write(
    conn: &Connection,
    config: &Config,
    label: &str,
    keep_staging: impl Into<StagingKeep>,
) -> StagingRelease {
    use crate::staging::release::Hold;
    let hold = match keep_staging.into() {
        StagingKeep::All => return StagingRelease::Kept,
        // Item 154's default, which item 217 leaves standing.
        StagingKeep::Release => Hold::CopyFloor,
        StagingKeep::UntilEveryLocation => Hold::EveryLocation,
    };
    let outcome = crate::staging::release::unit_ids_written_to(conn, label).and_then(|ids| {
        if ids.is_empty() {
            Ok(None)
        } else {
            crate::staging::release::release_if_covered_holding(conn, config, &ids, hold).map(Some)
        }
    });
    match outcome {
        Ok(None) => StagingRelease::NothingWritten,
        Ok(Some(o)) => StagingRelease::of_outcome(o, hold),
        Err(e) => StagingRelease::Failed(crate::error::unfinished_after_seal(
            label,
            "releasing staging",
            &e,
            Some("tapectl stage clean"),
        )),
    }
}

/// What `--move-to` did once a copy was sealed and confirmed (issue #438).
#[derive(Debug)]
pub(crate) enum MoveAfterWrite {
    /// `--move-to` was not given.
    NotAsked,
    /// The volume and its cartridge now sit at `to`.
    Moved {
        to: String,
        outcome: crate::location::MoveOutcome,
    },
    /// The move failed after the copy stood (ADR-0012 2026-10-07 item 33):
    /// the warning to print, naming the `volume move` that finishes it. The
    /// write's exit status is unchanged.
    Failed { to: String, warning: String },
}

/// The move step of `volume write --move-to`, run only after the write
/// returned `Ok` — sealed and confirmed, quick or full. The one mover
/// `volume move` and `cartridge move` share
/// ([`crate::location::move_volume`]), so the shelf and the catalog
/// cannot drift (ADR-0011). Never fails the write: an error becomes
/// [`MoveAfterWrite::Failed`].
pub(crate) fn move_after_write(
    conn: &Connection,
    label: &str,
    move_to: Option<&str>,
) -> MoveAfterWrite {
    let Some(to) = move_to else {
        return MoveAfterWrite::NotAsked;
    };
    match crate::location::move_volume(conn, label, to, false) {
        Ok(outcome) => MoveAfterWrite::Moved {
            to: to.trim().to_string(),
            outcome,
        },
        Err(e) => MoveAfterWrite::Failed {
            to: to.to_string(),
            warning: crate::error::unfinished_after_seal(
                label,
                "moving the volume",
                &e,
                Some(&format!("tapectl volume move {label} --to {to}")),
            ),
        },
    }
}
