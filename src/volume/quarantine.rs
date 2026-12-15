//! A volume's quarantine: the write path's record of one and the error it
//! exits on, and a verify's quarantine on medium evidence and return to
//! service. Moved unchanged out of `volume/write.rs` (finding A5).

use rusqlite::{params, Connection};
use tracing::warn;

use crate::db::events;
use crate::error::{Result, TapectlError};
use crate::store::Tier;

use super::session::QuarantineReason;
use super::write::describe_quarantine;

/// The log target the moved events keep: they were `volume::write`'s before
/// finding A5 moved them here, and an operator's log filter names that
/// target (the precedent is `tape::contact_runner::sweep`, item 343).
const LOG_TARGET: &str = "tapectl::volume::write";

/// The ONE writer of a WRITE-path quarantine's `write_quarantined` event —
/// reached from `confirm`'s `Quarantined` arm (either path: a fresh seal or a
/// resume's re-confirm) and from `resume`'s own divergence findings (the
/// resume-only arms). Confirm's OTHER non-Sealed outcome, `Inconclusive`
/// (ADR-0012's 2026-09-18 amendment, issues #260/#267), is deliberately NOT
/// routed here — it never touches `observed_condition`, so there is no
/// quarantine fact to record; see `finish_confirm`'s own arm. ADR-0001
/// contact-time divergence.
///
/// **Called only inside `session::record_quarantine`'s transaction** (issue
/// #324), alongside `volumes.observed_condition = 'quarantined'` (ADR-0012's
/// 2026-09-17 amendment, issue #242 — `status` is left untouched) and
/// `writes.status = 'aborted'`. The event is the recorded abort time
/// `InterruptedSession::adopt_aborted` needs (ADR-0012, 2026-09-23); written
/// after that commit, as it once was here, a crash between the two left an
/// aborted session with no recorded abort, refused by `volume resume`
/// forever. `conn` is that transaction. The command's exit is
/// [`quarantine_error`]'s, which writes nothing.
///
/// **Deliberately not factored together with
/// [`quarantine_on_medium_evidence`]'s event**, issue #234's peer under
/// ADR-0012. The two rows are different SHAPES, not just different action
/// names: this one carries its reason in `new_value` with no `field` (the
/// status write is not its own), and the verify one is a genuine field
/// change (`field = 'status'`, old -> new) with its reason in `details`.
/// Routing both through one helper silently moved this reason from
/// `new_value` to `details` — an operator-visible change to `report events`
/// on a path issue #234 was explicitly not supposed to touch. The two acts
/// answer to different ADRs and record different facts; sharing a writer
/// bought nothing and cost a regression.
pub(crate) fn log_quarantine(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    reason: &QuarantineReason,
) -> Result<()> {
    let reason = describe_quarantine(reason);
    events::log_event(
        conn,
        "volume",
        volume_id,
        Some(label),
        "write_quarantined",
        None,
        None,
        Some(&reason),
        None,
        None,
    )?;
    Ok(())
}

/// The `Err` a write-path quarantine exits on. Reports only: the facts
/// (condition, `writes` rows, event) were recorded together by
/// `session::record_quarantine` before the outcome reached the caller.
pub(crate) fn quarantine_error(label: &str, reason: &QuarantineReason) -> TapectlError {
    // Exit 6 (ADR-0012, 2026-10-07 item 20; issue #408).
    TapectlError::WriteQuarantined(format!(
        "volume \"{label}\" quarantined: {}",
        describe_quarantine(reason)
    ))
}

/// What a failed verify did to `volumes.observed_condition`, when it did
/// anything (ADR-0012's 2026-09-17 amendment "the status column is the
/// operator's; a medium's condition is its own fact", issue #242; the
/// verify path's OWN quarantine ruling is the earlier 2026-09-17 amendment,
/// issue #234). Before issue #242, this recorded `volumes.status`; a verify
/// never writes `status` at all now.
///
/// Carries the condition it replaced, not just "quarantined happened": a
/// volume whose medium was ALREADY known bad is a different fact from one
/// this verify took out of service, and a report that said `quarantined:
/// true` for both would be lying about one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineEffect {
    /// `volumes.observed_condition` immediately before this verify wrote
    /// `quarantined` — always `"ok"` or `"quarantined"` (the column's own
    /// closed set, migration 017).
    pub previous_condition: String,
    /// The mismatches that proved the medium is bad — a subset of
    /// [`VerifyReport::mismatches`](super::verify::VerifyReport::mismatches),
    /// so an operator reads the reason next to the consequence rather than
    /// having to re-derive it.
    pub proof: Vec<crate::store::Mismatch>,
}

impl QuarantineEffect {
    /// Whether this verify actually changed the volume's condition. `false`
    /// when it was already `quarantined` — the evidence is fresh, the
    /// condition is not new.
    pub fn condition_changed(&self) -> bool {
        self.previous_condition != "quarantined"
    }
}

/// One sentence naming the failures that prove the medium is bad, for the
/// `events` row and the operator-facing message.
fn describe_medium_evidence(proof: &[&crate::store::Mismatch]) -> String {
    let named = proof
        .iter()
        .map(|m| format!("position {} {}", m.position, m.kind.label()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "verify found {} failure(s) proving the medium is bad: {named}",
        proof.len()
    )
}

/// What a clean full verify did to `volumes.observed_condition`
/// (ADR-0012's 2026-09-18 amendment, issue #268).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionCleared {
    /// The condition this verify replaced — always `"quarantined"`, since a
    /// volume already `"ok"` is left alone and reported as no change.
    pub previous_condition: String,
}

/// **Return a volume to service when a FULL verify finds nothing wrong**
/// (ADR-0012's 2026-09-18 amendment, issue #268) — the inverse of
/// [`quarantine_on_medium_evidence`], and until that amendment it did not
/// exist. Every one of the twelve `SET observed_condition` sites wrote
/// `'quarantined'`; none wrote `'ok'`, and `catalog rebuild` only records a
/// mismatch rather than clearing it. So a quarantine was permanent whatever
/// produced it, which is exactly what made a FALSE one worth arguing about.
///
/// The justification is definitional rather than a policy preference: the
/// column holds what tapectl *observed* about the medium, so a later and
/// better observation is the thing entitled to update it. That is also why
/// this is not an operator override — a `clear-condition` command was
/// considered and rejected in the same ruling, because the condition is
/// evidence and evidence is replaced by gathering more of it.
///
/// **Only [`Tier::Integrity`] clears it.** A navigable verify checks the
/// map, not the bytes, so it cannot license the claim that the medium is
/// sound; a lesser tier leaves the condition exactly as it found it. That
/// asymmetry is the whole reason this takes `tier` rather than inferring
/// "clean" from an empty mismatch list, which a quick verify also produces.
///
/// `status` is never touched here, for the same reason the quarantine half
/// does not touch it: it is the operator's column.
pub(crate) fn clear_condition_on_clean_full_verify(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    tier: Tier,
    evidence: &crate::store::Evidence,
) -> Result<Option<ConditionCleared>> {
    if tier != Tier::Integrity || !evidence.mismatches.is_empty() {
        return Ok(None);
    }
    let previous_condition: String = conn.query_row(
        "SELECT observed_condition FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    if previous_condition == "ok" {
        // Nothing to report: a clean verify of a healthy volume is the
        // ordinary case and must not write an events row on every run.
        return Ok(None);
    }
    // #582 (item 302): the quarantine of a row a rebuild recorded from a seal
    // it could not read is not the medium's condition a verify observes: the
    // tape may be sealed, and returning the row to service would make it a
    // write target. A rebuild that reads the seal finishes the record.
    if crate::volume::rebuild::seal_unreadable_pending(conn, volume_id)? {
        return Ok(None);
    }
    conn.execute(
        "UPDATE volumes SET observed_condition = 'ok' WHERE id = ?1",
        params![volume_id],
    )?;
    events::log_event(
        conn,
        "volume",
        volume_id,
        Some(label),
        "verify_cleared",
        Some("observed_condition"),
        Some(previous_condition.as_str()),
        Some("ok"),
        Some("a full verify read every file back and found no mismatch"),
        None,
    )?;
    warn!(target: LOG_TARGET,
        label = label,
        previous_condition = %previous_condition,
        "volume returned to service by a clean full verify"
    );
    Ok(Some(ConditionCleared { previous_condition }))
}

/// **ADR-0012, amendment of 2026-09-17 (issue #234): quarantine a volume a
/// verify PROVED unreadable — and only then.**
///
/// The ADR names a failed verify twice as the escape from its own Tier-3
/// refusal (`destructive::refuse_last_eligible_copy`, which takes no
/// flag by construction), and from the rule that an operator's `status` is
/// never overwritten by anything tapectl merely observes. No verify path
/// wrote a status at all before issue #234, so the escape did not exist: an
/// operator holding the only copy of a tape they had proved unreadable met
/// a refusal that named no flag and had no command that changed anything.
///
/// The predicate is [`crate::store::Evidence::medium_evidence`], never
/// "the verify failed": a dirty drive, a wrong block size, a transient SCSI
/// error or a tape not loaded must leave the volume exactly as it was,
/// because `quarantined` is precisely what makes a volume stop counting as
/// a copy and a false one silently takes real coverage to zero.
///
/// **Never returns `Err` for the quarantine itself.** A propagated error
/// from `volume_verify` means verify did not complete, which is not
/// evidence about the medium; and `volume verify` reports failure through
/// [`VerifyReport`](super::verify::VerifyReport), never through `Err` (the
/// mhvtl corruption-parity test pins that). Only a database failure can error here.
///
/// **The column, since ADR-0012's later 2026-09-17 amendment ("the status
/// column is the operator's; a medium's condition is its own fact", issue
/// #242): `observed_condition`, never `status`.** Verifying a `retired`
/// volume is a reasonable thing to do (before disposal, before trusting a
/// warehouse deposit, or simply to learn whether a condemned tape is still
/// readable), and under ADR-0011 `retired` means unfit-to-write, not
/// unreadable — so a verify that overwrote it would destroy the operator's
/// own fact for one tapectl merely observed. The `UPDATE` is unconditional
/// on the volume's current CONDITION (matching `session.rs`'s three
/// quarantine writers, which target the same column for the same reason),
/// but `status` itself is never touched here. The condition it replaced is
/// recorded in the `events` row and returned, so nothing is lost: the
/// catalog carries "the operator tried to read this and it failed", which
/// is the fact the amendment says must exist.
pub(crate) fn quarantine_on_medium_evidence(
    conn: &Connection,
    volume_id: i64,
    label: &str,
    evidence: &crate::store::Evidence,
) -> Result<Option<QuarantineEffect>> {
    let proof = evidence.medium_evidence();
    if proof.is_empty() {
        return Ok(None);
    }
    let previous_condition: String = conn.query_row(
        "SELECT observed_condition FROM volumes WHERE id = ?1",
        params![volume_id],
        |r| r.get(0),
    )?;
    conn.execute(
        "UPDATE volumes SET observed_condition = 'quarantined' WHERE id = ?1",
        params![volume_id],
    )?;
    let reason = describe_medium_evidence(&proof);
    // A genuine field change, recorded as one: this function owns BOTH the
    // condition write and the row that explains it, so `old_value` ->
    // `new_value` is the transition it just made and `details` carries why.
    // That is a different row shape from [`log_quarantine`]'s, on purpose —
    // see its doc.
    events::log_event(
        conn,
        "volume",
        volume_id,
        Some(label),
        "verify_quarantined",
        Some("observed_condition"),
        Some(previous_condition.as_str()),
        Some("quarantined"),
        Some(&reason),
        None,
    )?;
    warn!(target: LOG_TARGET,
        label = label,
        previous_condition = %previous_condition,
        reason = %reason,
        "volume quarantined by a failed verify"
    );
    Ok(Some(QuarantineEffect {
        previous_condition,
        proof: proof.into_iter().cloned().collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::write::{
        seed_one_slice_fixture, volume_condition, volume_events, volume_status,
    };

    /// One `Evidence` with exactly one mismatch of `kind`, as `chain_walk`
    /// would have returned it.
    fn evidence_of(kind: crate::store::MismatchKind) -> crate::store::Evidence {
        crate::store::Evidence {
            tier: Tier::Integrity,
            files_checked: 2,
            mismatches: vec![crate::store::Mismatch {
                position: 3,
                kind,
                expected: "front index present and readable".into(),
                actual: "read failed: Input/output error".into(),
            }],
        }
    }

    /// THE crux of ADR-0012's 2026-09-17 amendment.
    ///
    /// `FrontIndexUnreadable` is produced by `store.rs` from a genuine I/O
    /// or transport error and from a short read; neither tells a bad tape
    /// from a dirty drive, a wrong block size or a transient SCSI error. It
    /// must leave the volume EXACTLY as it was, because `quarantined` is
    /// what makes a volume stop counting as a copy — a false one silently
    /// takes real coverage to zero, and a bad drive would condemn a library
    /// one cartridge at a time.
    ///
    /// Driven through the seam rather than a fixture because
    /// `volume_verify_with_store` reads File 3 itself before `confirm`, so
    /// no MemStore tape can reach this kind: a File 3 it cannot read fails
    /// earlier, as an `Err`. On a real drive it is exactly the transient
    /// case, which is why the arm exists at all.
    #[test]
    fn a_front_index_unreadable_failure_does_not_quarantine() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"bytes that were never even reached. ".repeat(4);
        seed_one_slice_fixture(&conn, "Q-FI", "q-fi-unit", 4, &good, "completed", "current");
        conn.execute(
            "UPDATE volumes SET status = 'sealed' WHERE label = 'Q-FI'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-FI'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let effect = quarantine_on_medium_evidence(
            &conn,
            volume_id,
            "Q-FI",
            &evidence_of(crate::store::MismatchKind::FrontIndexUnreadable),
        )
        .unwrap();

        assert!(effect.is_none(), "\"could not read it today\" is not proof");
        assert_eq!(volume_status(&conn, "Q-FI"), "sealed");
        assert_eq!(volume_condition(&conn, "Q-FI"), "ok");
        assert!(volume_events(&conn, "Q-FI").is_empty());
    }

    /// **A passing FULL verify returns the volume to service** (ADR-0012's
    /// 2026-09-18 amendment, issue #268). Nothing in the tree ever wrote
    /// `observed_condition` back to `'ok'` — twelve write sites, all writing
    /// `'quarantined'` — so every quarantine was permanent whatever caused
    /// it, which is what made a false one expensive enough to argue about.
    ///
    /// The column holds what tapectl OBSERVED about the medium, so a later
    /// and better observation is precisely the thing entitled to update it.
    /// The operator instinct this serves — clean the drive, verify again —
    /// is one the tool should reward.
    #[test]
    fn a_clean_full_verify_returns_a_quarantined_volume_to_service() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"bytes that verify cleanly. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-BACK",
            "q-back-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed', observed_condition = 'quarantined' \
             WHERE label = 'Q-BACK'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-BACK'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let cleared = clear_condition_on_clean_full_verify(
            &conn,
            volume_id,
            "Q-BACK",
            Tier::Integrity,
            &crate::store::Evidence {
                tier: Tier::Integrity,
                files_checked: 1,
                mismatches: vec![],
            },
        )
        .unwrap();

        assert!(
            cleared.is_some(),
            "a clean full verify must clear the condition it found"
        );
        assert_eq!(cleared.unwrap().previous_condition, "quarantined");
        assert_eq!(volume_condition(&conn, "Q-BACK"), "ok");
        assert_eq!(
            volume_status(&conn, "Q-BACK"),
            "sealed",
            "clearing the condition must not touch the operator's status"
        );
        assert!(
            !volume_events(&conn, "Q-BACK").is_empty(),
            "the return to service is a fact and must be recorded"
        );
    }

    /// A NAVIGABLE verify is not enough. Only a full readback can license
    /// the claim that the medium is sound, so a lesser tier leaves the
    /// condition exactly as it found it (ADR-0012, same amendment).
    #[test]
    fn a_quick_verify_does_not_clear_the_condition() {
        let conn = crate::db::open_memory().unwrap();
        let good = b"bytes. ".repeat(4);
        seed_one_slice_fixture(
            &conn,
            "Q-QUICK",
            "q-quick-unit",
            4,
            &good,
            "completed",
            "current",
        );
        conn.execute(
            "UPDATE volumes SET status = 'sealed', observed_condition = 'quarantined' \
             WHERE label = 'Q-QUICK'",
            [],
        )
        .unwrap();
        let volume_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'Q-QUICK'", [], |r| {
                r.get(0)
            })
            .unwrap();

        let cleared = clear_condition_on_clean_full_verify(
            &conn,
            volume_id,
            "Q-QUICK",
            Tier::Navigable,
            &crate::store::Evidence {
                tier: Tier::Navigable,
                files_checked: 1,
                mismatches: vec![],
            },
        )
        .unwrap();

        assert!(
            cleared.is_none(),
            "a quick verify proves nothing about the medium"
        );
        assert_eq!(volume_condition(&conn, "Q-QUICK"), "quarantined");
    }

    /// The other three medium-proving kinds reach the status write through
    /// the same seam, and the two non-proving ones do not. Asserted against
    /// a REAL row each time rather than against the predicate, so a wiring
    /// mistake (say, filtering on the wrong side) cannot pass.
    #[test]
    fn the_seam_quarantines_exactly_the_medium_proving_kinds() {
        use crate::store::MismatchKind::*;
        for (kind, expect_quarantine) in [
            (ContentHashMismatch, true),
            (FrontIndexDivergesFromSeal, true),
            (FrontIndexInconsistent, true),
            (NavigationDisagreement, true),
            // Issue #239: the kind that used to be folded into
            // `ContentHashMismatch` and so reached the condition write.
            (ContentUnreadable, false),
            (FrontIndexUnreadable, false),
            (SealUnreadable, false),
            // #420 (`volume-format-v3.md` §6 step 3): the seal and the
            // catalog disagree about where the tape ended — inconclusive.
            (EndedAfterDisagrees, false),
        ] {
            let conn = crate::db::open_memory().unwrap();
            let good = b"fixture bytes. ".repeat(4);
            let label = "Q-SEAM";
            seed_one_slice_fixture(
                &conn,
                label,
                "q-seam-unit",
                4,
                &good,
                "completed",
                "current",
            );
            conn.execute(
                "UPDATE volumes SET status = 'sealed' WHERE label = ?1",
                params![label],
            )
            .unwrap();
            let volume_id: i64 = conn
                .query_row(
                    "SELECT id FROM volumes WHERE label = ?1",
                    params![label],
                    |r| r.get(0),
                )
                .unwrap();

            quarantine_on_medium_evidence(&conn, volume_id, label, &evidence_of(kind)).unwrap();
            // Issue #242: `status` never moves here, regardless of kind --
            // only `observed_condition` can.
            assert_eq!(
                volume_status(&conn, label),
                "sealed",
                "{}: a verify must never move volumes.status",
                kind.label()
            );
            let expected_condition = if expect_quarantine {
                "quarantined"
            } else {
                "ok"
            };
            assert_eq!(
                volume_condition(&conn, label),
                expected_condition,
                "{} must leave the volume's condition {expected_condition}",
                kind.label()
            );
        }
    }
}
