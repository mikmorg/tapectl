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
    /// absorbed into it (#478: `slices_released`, `slices_short`); and the
    /// units released, by name (review 15 B2-3: `units_released` names
    /// them on a full release too).
    Released(crate::staging::clean::CleanReport, Vec<String>),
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
            StagingRelease::Released(cleaned, o.released_units)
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

/// What the follow-through is asked to do once a copy is sealed and
/// confirmed: the two things it reads, and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AfterSeal<'a> {
    /// Where to move the volume, AS THE CALLER HOLDS IT: never trimmed here.
    /// `volume write` and `collection run` pass the operator's text, `volume
    /// resume` the move [`crate::volume::write::PostSeal`] kept (trimmed
    /// there). The mover trims for its lookup and a [`MoveAfterWrite::Moved`]
    /// names the place trimmed; a [`MoveAfterWrite::Failed`] and the command
    /// that finishes it keep the text as given.
    pub(crate) move_to: Option<&'a str>,
    /// What staging keeps.
    pub(crate) keep: StagingKeep,
}

impl AfterSeal<'static> {
    /// No move, and `keep` kept: `volume rewrite`, and the proofs that
    /// release after a write of their own.
    pub(crate) fn keeping(keep: impl Into<StagingKeep>) -> Self {
        AfterSeal {
            move_to: None,
            keep: keep.into(),
        }
    }
}

/// What a resume decided to keep ([`crate::volume::write::PostSeal`]):
/// its move as it holds it, and the most it was asked to keep
/// (`--keep-staging` over `--keep-staging-for-locations` over neither).
impl<'a> From<&'a crate::volume::write::PostSeal> for AfterSeal<'a> {
    fn from(post_seal: &'a crate::volume::write::PostSeal) -> Self {
        let keep = if post_seal.keep_staging {
            StagingKeep::All
        } else if post_seal.keep_staging_for_locations {
            StagingKeep::UntilEveryLocation
        } else {
            StagingKeep::Release
        };
        AfterSeal {
            move_to: post_seal.move_to.as_deref(),
            keep,
        }
    }
}

/// What the follow-through did: the move, and the staging release.
#[derive(Debug)]
pub(crate) struct Followed {
    pub(crate) moved: MoveAfterWrite,
    pub(crate) release: StagingRelease,
}

/// What follows a seal for `volume write`, `volume resume` and `volume
/// rewrite`: the move asked for, then the release of the units `label`
/// holds a completed write or a range of, by [`follow_with`]'s order.
///
/// Its caller runs it only once the write, resume or rewrite returned `Ok`
/// (sealed AND confirmed, quick or full): it cannot tell. It never fails
/// and never prints: a failed move is [`MoveAfterWrite::Failed`] and a
/// failed release [`StagingRelease::Failed`], each a warning carrying the
/// command that finishes it (ADR-0012 item 33), and the caller prints the
/// release before the move. `keep == All` runs no release SQL. Run again,
/// it is an "already there" move and the release judged again.
pub(crate) fn follow(
    conn: &Connection,
    config: &Config,
    label: &str,
    after: AfterSeal<'_>,
) -> Followed {
    let (moved, release) = follow_with(conn, label, after.move_to, || {
        release_staging_after_write(conn, config, label, after.keep)
    });
    Followed { moved, release }
}

/// The order of what follows a seal, written once: the move of `label` to
/// `move_to` (none when `None`), then `release`, even after a failed move.
/// The release judges the tape where it now sits: under
/// `--keep-staging-for-locations` a tape counts at a place only once it is
/// there (ADR-0012 item 150), and a move that failed left it where it was.
/// [`follow`] is one release at this seam; `collection run`'s, over the
/// same units ([`release_units_written_to`]) with its own report, is the
/// other.
pub(crate) fn follow_with<R>(
    conn: &Connection,
    label: &str,
    move_to: Option<&str>,
    release: impl FnOnce() -> R,
) -> (MoveAfterWrite, R) {
    let moved = move_after_write(conn, label, move_to);
    (moved, release())
}

/// The release step of `volume write` / `volume resume`, run only after the
/// write returned `Ok` — sealed and confirmed, quick or full — and after the
/// tape was moved, if a move was asked: the per-location targets
/// `--keep-staging-for-locations` waits for count a tape where it now sits.
/// Per unit (ADR-0012 item 217). The rule is the one
/// `collection run` applies, through the same function
/// ([`release_units_written_to`]), over the units the volume now holds a
/// completed write or a range of. Never fails the write: an error
/// becomes [`StagingRelease::Failed`], the warning naming the step and
/// `tapectl stage clean`, which finishes it.
fn release_staging_after_write(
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
    match release_units_written_to(conn, config, label, hold) {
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

/// The release after a seal of `label`, judged over every unit the volume
/// holds a completed write or a range of
/// ([`crate::staging::release::unit_ids_written_to`]), each on its own under
/// `hold` ([`crate::staging::release::release_if_covered_holding`]); `None`
/// when it holds none. The one scope of every release after a seal: `volume
/// write`, `volume resume` and `volume rewrite` through [`follow`], and
/// `collection run`, which writes every staged set and so judges every unit
/// the tape took, not only its batch's (finding W8, ADR-0012 item 347 Q25).
pub(crate) fn release_units_written_to(
    conn: &Connection,
    config: &Config,
    label: &str,
    hold: crate::staging::release::Hold,
) -> crate::error::Result<Option<crate::staging::release::ReleaseOutcome>> {
    let ids = crate::staging::release::unit_ids_written_to(conn, label)?;
    if ids.is_empty() {
        return Ok(None);
    }
    crate::staging::release::release_if_covered_holding(conn, config, &ids, hold).map(Some)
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
fn move_after_write(conn: &Connection, label: &str, move_to: Option<&str>) -> MoveAfterWrite {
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
                Some(&format!(
                    "tapectl volume move {label} --to {}",
                    crate::unit::shell_word(to.trim())
                )),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::staging::release::fixtures::*;
    use rusqlite::params;

    const NEW: &str = "V-NEW";

    /// `home` and `offsite`, and `unit_id`'s `copies_at` `{"home":1,
    /// "offsite":1}` (frozen: the fixture's units have no source).
    fn two_targets(conn: &Connection, unit_id: i64) {
        conn.execute_batch(
            "INSERT INTO locations (name, kind) VALUES ('home', 'shelf');
             INSERT INTO locations (name, kind) VALUES ('offsite', 'shelf');",
        )
        .unwrap();
        conn.execute(
            "UPDATE units SET copies_at_frozen = '{\"home\":1,\"offsite\":1}' WHERE id = ?1",
            params![unit_id],
        )
        .unwrap();
    }

    fn location_of(conn: &Connection, label: &str) -> Option<i64> {
        conn.query_row(
            "SELECT location_id FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn location_id(conn: &Connection, name: &str) -> i64 {
        conn.query_row(
            "SELECT id FROM locations WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A unit whose copy floor (2) and both targets would be met by one copy
    /// on `home` and the new one, `V-NEW`, on `offsite`: the copy on `home`
    /// is there already, `V-NEW` is sealed with a completed write and sits
    /// nowhere yet.
    fn one_copy_home_and_a_new_one(
        conn: &Connection,
        dir: &std::path::Path,
    ) -> crate::staging::release::fixtures::Staged {
        let alpha = unit(conn, tenant(conn), "testlib/alpha");
        two_targets(conn, alpha);
        let s = staged_version(conn, alpha, 1, "current", dir, 1);
        conn.execute(
            "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')
              WHERE label = ?1",
            params![s.volumes[0]],
        )
        .unwrap();
        add_write(conn, &s, NEW, "sealed", "completed");
        s
    }

    /// The move runs before the release, so the release judges the tape at
    /// the place it was sent: under `--keep-staging-for-locations` the new
    /// copy counts at `offsite` only once it is there (ADR-0012 item 150).
    /// The control is the same catalog with no move, whose unit is held for
    /// `offsite`; with the order swapped the first case would read the same.
    #[test]
    fn the_move_runs_before_the_release() {
        for move_to in [Some("offsite"), None] {
            let conn = db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), 2);
            let s = one_copy_home_and_a_new_one(&conn, dir.path());

            let followed = follow(
                &conn,
                &config,
                NEW,
                AfterSeal {
                    move_to,
                    keep: StagingKeep::UntilEveryLocation,
                },
            );
            match move_to {
                Some(_) => {
                    assert!(
                        matches!(&followed.moved, MoveAfterWrite::Moved { to, .. } if to == "offsite"),
                        "{:?}",
                        followed.moved
                    );
                    assert!(
                        matches!(followed.release, StagingRelease::Released(..)),
                        "{:?}",
                        followed.release
                    );
                    assert_eq!(stage_set_status(&conn, s.stage_set_id), "cleaned");
                }
                None => {
                    assert!(matches!(followed.moved, MoveAfterWrite::NotAsked));
                    let StagingRelease::Retained { units, .. } = &followed.release else {
                        panic!("held for offsite: {:?}", followed.release);
                    };
                    assert_eq!(units.len(), 1);
                    let short: Vec<&str> = units[0]
                        .short_at
                        .iter()
                        .map(|s| s.location.as_str())
                        .collect();
                    assert_eq!(short, ["offsite"]);
                    assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
                }
            }
        }
    }

    /// `follow_with` hands its release a tape already moved: the closure
    /// reads `V-NEW` at the destination. The control, with no move, reads
    /// it where it was. This holds `collection run`'s order, whose release
    /// is its own closure, with no source scan.
    #[test]
    fn follow_with_hands_the_release_a_moved_tape() {
        for move_to in [Some("offsite"), None] {
            let conn = db::open_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            one_copy_home_and_a_new_one(&conn, dir.path());
            conn.execute(
                "UPDATE volumes SET location_id = (SELECT id FROM locations WHERE name = 'home')
                  WHERE label = ?1",
                params![NEW],
            )
            .unwrap();

            let (moved, seen) = follow_with(&conn, NEW, move_to, || location_of(&conn, NEW));
            match move_to {
                Some(_) => {
                    assert!(matches!(moved, MoveAfterWrite::Moved { .. }), "{moved:?}");
                    assert_eq!(seen, Some(location_id(&conn, "offsite")));
                }
                None => {
                    assert!(matches!(moved, MoveAfterWrite::NotAsked));
                    assert_eq!(seen, Some(location_id(&conn, "home")));
                }
            }
        }
    }

    /// A move that fails keeps the destination as the caller gave it, in
    /// the warning's finishing command too, and the release still runs,
    /// judging the tape where it was left: still short at `offsite`.
    #[test]
    fn a_failed_move_keeps_the_text_as_given_and_still_releases() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), 2);
        let s = one_copy_home_and_a_new_one(&conn, dir.path());

        let followed = follow(
            &conn,
            &config,
            NEW,
            AfterSeal {
                move_to: Some(" no where "),
                keep: StagingKeep::UntilEveryLocation,
            },
        );
        let MoveAfterWrite::Failed { to, warning } = &followed.moved else {
            panic!("no such location: {:?}", followed.moved);
        };
        assert_eq!(to, " no where ");
        assert!(
            warning.ends_with("To finish it: tapectl volume move V-NEW --to 'no where'"),
            "{warning}"
        );
        assert_eq!(
            location_of(&conn, NEW),
            None,
            "the tape was left where it was"
        );
        let StagingRelease::Retained { units, .. } = &followed.release else {
            panic!("the release ran: {:?}", followed.release);
        };
        assert_eq!(units[0].short_at[0].location, "offsite");
        assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
    }

    /// `--keep-staging` with no move asks the catalog nothing: on a
    /// connection with no schema at all it is `NotAsked` and `Kept`. The
    /// positive control is the default release on the same connection,
    /// whose query fails.
    #[test]
    fn kept_runs_no_query() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let config = Config::default();

        let kept = follow(&conn, &config, NEW, AfterSeal::keeping(true));
        assert!(matches!(kept.moved, MoveAfterWrite::NotAsked));
        assert!(
            matches!(kept.release, StagingRelease::Kept),
            "{:?}",
            kept.release
        );

        let released = follow(&conn, &config, NEW, AfterSeal::keeping(false));
        assert!(matches!(released.moved, MoveAfterWrite::NotAsked));
        assert!(
            matches!(released.release, StagingRelease::Failed(_)),
            "the query ran: {:?}",
            released.release
        );
    }

    /// A volume that holds no completed write and no range has nothing to
    /// judge, and the staged set it was planned for stays staged.
    #[test]
    fn a_volume_with_no_completed_write_is_nothing_written() {
        let conn = db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), 1);
        let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
        let s = staged_version(&conn, alpha, 1, "current", dir.path(), 0);
        add_write(&conn, &s, NEW, "sealed", "failed");

        let followed = follow(&conn, &config, NEW, AfterSeal::keeping(false));
        assert!(matches!(followed.moved, MoveAfterWrite::NotAsked));
        assert!(
            matches!(followed.release, StagingRelease::NothingWritten),
            "{:?}",
            followed.release
        );
        assert_eq!(stage_set_status(&conn, s.stage_set_id), "staged");
        assert!(s.file.exists());
    }

    /// What a resume kept becomes the follow-through's ask: `--keep-staging`
    /// over `--keep-staging-for-locations` over neither, and the move as
    /// the resume holds it, a padded one still padded.
    #[test]
    fn after_seal_from_post_seal_keeps_the_most_asked() {
        for (keep_staging, keep_staging_for_locations, keep) in [
            (true, true, StagingKeep::All),
            (true, false, StagingKeep::All),
            (false, true, StagingKeep::UntilEveryLocation),
            (false, false, StagingKeep::Release),
        ] {
            let post_seal = crate::volume::write::PostSeal {
                full_confirm: false,
                move_to: Some(" offsite ".to_string()),
                keep_staging,
                keep_staging_for_locations,
                recorded: None,
            };
            assert_eq!(
                AfterSeal::from(&post_seal),
                AfterSeal {
                    move_to: Some(" offsite "),
                    keep
                },
                "{keep_staging} {keep_staging_for_locations}"
            );
        }
        let none = crate::volume::write::PostSeal {
            full_confirm: true,
            move_to: None,
            keep_staging: false,
            keep_staging_for_locations: false,
            recorded: None,
        };
        assert_eq!(AfterSeal::from(&none), AfterSeal::keeping(false));
    }

    /// The release after a seal is made here and nowhere else: the
    /// production code of `volume write`'s, `volume resume`'s, `volume
    /// rewrite`'s and `collection run`'s modules never asks the release's
    /// two primitives itself, and the library never reaches the
    /// follow-through (or the mover) through the CLI. Not a ban on
    /// `crate::cli::volume::` as a whole: rewrite keeps its drive adapter's
    /// `DEFAULT_BLOCK_SIZE` and `crate::cli::consent` on purpose.
    #[test]
    fn only_the_follow_through_releases_after_a_seal() {
        // Every `#[cfg(test)]` module dropped, wherever it stands (issue
        // #654, the shared cut).
        fn production(name: &str, src: &'static str) -> String {
            assert!(!src.is_empty(), "{name}: read nothing");
            let production = crate::source_walk::production_text(src);
            assert!(
                production.len() < src.len(),
                "{name}: no test module to cut at"
            );
            production
        }
        let callers = [
            (
                "cli/volume.rs",
                production("cli/volume.rs", include_str!("../cli/volume.rs")),
            ),
            (
                "cli/collection.rs",
                production("cli/collection.rs", include_str!("../cli/collection.rs")),
            ),
            (
                "collection/batch.rs",
                production(
                    "collection/batch.rs",
                    include_str!("../collection/batch.rs"),
                ),
            ),
            (
                "volume/rewrite.rs",
                production("volume/rewrite.rs", include_str!("../volume/rewrite.rs")),
            ),
            (
                "volume/write.rs",
                production("volume/write.rs", include_str!("../volume/write.rs")),
            ),
            // volume/verify.rs, moved out of write.rs (A5).
            (
                "volume/verify.rs",
                production("volume/verify.rs", include_str!("../volume/verify.rs")),
            ),
            // volume/recovery.rs, moved out of write.rs (A5).
            (
                "volume/recovery.rs",
                production("volume/recovery.rs", include_str!("../volume/recovery.rs")),
            ),
        ];
        // Every production file, not the list above (review round 2's A3):
        // a file split out next (quick_archive.rs, quarantine.rs, recorded.rs
        // were) is read without a list edit. Comment lines dropped.
        let sources = crate::source_walk::production_sources();
        for read in [
            "cli/quick_archive.rs",
            "volume/quarantine.rs",
            "volume/recorded.rs",
        ] {
            assert!(
                sources.iter().any(|(p, _)| p == read),
                "positive control: {read} was read"
            );
        }
        for (name, text) in &sources {
            if name == "staging/release.rs" || name == "staging/post_seal.rs" {
                continue;
            }
            let src: String = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .map(|l| format!("{l}\n"))
                .collect();
            for primitive in ["unit_ids_written_to(", "release_if_covered_holding("] {
                assert!(
                    !src.contains(primitive),
                    "{name} asks {primitive}..) itself: the release after a seal is \
                     post_seal's"
                );
            }
        }
        for (name, src) in [&callers[2], &callers[3]] {
            for up in [
                "cli::volume::move_after_write",
                "cli::volume::release_staging_after_write",
                "cli::volume::StagingRelease",
                "cli::volume::StagingKeep",
                "cli::volume::MoveAfterWrite",
                "cli::location::move_",
            ] {
                assert!(!src.contains(up), "{name} reaches {up} through the CLI");
            }
        }
        let own = production("staging/post_seal.rs", include_str!("post_seal.rs"));
        assert!(
            !own.contains("crate::cli::"),
            "post_seal calls up into the CLI"
        );

        // Positive controls: the scan reads the code that follows a seal.
        for needle in [
            "unit_ids_written_to(",
            "release_if_covered_holding(",
            "fn follow_with<R>(",
        ] {
            assert!(own.contains(needle), "post_seal.rs has no {needle}");
        }
        assert!(
            callers[2].1.contains("post_seal::follow_with("),
            "collection run follows its seal through post_seal"
        );
        assert!(
            callers[3].1.contains("post_seal::follow("),
            "volume rewrite follows its seal through post_seal"
        );
    }
}
