//! The retire family's impact analysis and the two consent tiers it
//! decides (ADR-0008): [`retire_impacts`], the Tier-3 floor
//! [`refuse_last_eligible_copy`], and the Tier-2 facts
//! [`below_policy_facts`].

use rusqlite::{params, Connection};

use crate::config::Config;
use crate::db::queries;
use crate::error::{Result, TapectlError};

/// One impacted unit's retire-impact row: its name/status, its remaining
/// ADR-0004-eligible copy count after the volume being retired is
/// excluded, and (issue #91) the per-volume evidence backing that
/// remaining coverage.
#[derive(Clone)]
pub(crate) struct RetireImpact {
    pub(crate) unit_name: String,
    pub(crate) unit_status: String,
    pub(crate) other_copies: i64,
    pub(crate) evidence: Vec<crate::policy::evidence::CoverageEvidence>,
    /// The CURRENT versions of this unit whose coverage the retirement
    /// actually CONSUMES, and what each would have left (ADR-0012, issue
    /// #147) — `policy::coverage::versions_at_stake`, the one derivation
    /// both consent tiers read.
    ///
    /// Deliberately NOT the same question as `other_copies`, which stays
    /// what it always was: a per-UNIT count across ANY snapshot the volume
    /// participates in, for DISPLAY and `--json`. The tiers cannot be read
    /// off that number. A unit can show two remaining copies there and
    /// still be losing the last copy of v2 (issue #153: a newer version is
    /// not a copy of an older one), and a unit can show zero there while
    /// the retirement removes nothing at all — the volume was quarantined,
    /// or every version on it was released. Both readings are wrong in a
    /// direction that matters, so the gates read these rows instead.
    ///
    /// EMPTY is the ordinary case for a volume that counts for nothing:
    /// quarantined, unsealed, already retired, or holding only released
    /// versions. Nothing gates on it then, which is the point.
    pub(crate) at_stake: Vec<crate::policy::coverage::VersionAtStake>,
}

/// The impact analysis behind `volume_retire`: one [`RetireImpact`] per
/// unit with a write that REACHED THE TAPE
/// (`policy::coverage::write_reaches_tape` — `completed`, `range`,
/// `in_progress`, or `interrupted`; issue #276, and #478 for `range`: a
/// range's slices are on the tape, maybe the only copy of them while its
/// span is in progress) on `vol_id`. Split out from the call site
/// (same reasoning as `report::copies_rows`/`audit::copy_count_for_unit`)
/// so the `other_copies` derivation is directly testable without going
/// anywhere near `volume_retire`'s consent gate — which reads real stdin
/// when `assume_yes` is false and a unit is genuinely at risk, exactly the
/// hazard `volume_retire_consent`'s tests are written to avoid.
///
/// Widened past plain `'completed'` for the same reason
/// `policy::coverage::versions_at_stake` was (issue #276): a volume whose
/// `seal()` succeeded but whose confirm went `Inconclusive` (or crashed
/// before confirm ran at all) leaves its `writes` row `in_progress` or
/// `interrupted`, never `completed` — and this DISPLAY must not be
/// narrower than that GATE, or an operator sees "no units impacted"
/// immediately above a refusal that names units.
///
/// `other_copies` is the ADR-0004 coverage derivation: does this unit
/// have a claim on some OTHER volume that is currently eligible (sealed,
/// unquarantined, unretired)? Routes through the shared predicate
/// (`policy::coverage::eligible`) — a write's own `completed` status only
/// proves its volume was sealed at write time, not that it still is
/// (issue #89). The volume being retired (`vol_id`) is excluded from its
/// own "other copies" by identity, not by status, since we are retiring
/// it regardless of what its current status happens to be. Issue #73: it
/// goes through `coverage::copy_count_expr`, so a recorded warehouse
/// deposit of some OTHER eligible volume counts as another copy.
pub(crate) fn retire_impacts(conn: &Connection, vol_id: i64) -> Result<Vec<RetireImpact>> {
    let sql = format!(
        "SELECT DISTINCT u.id, u.name, u.status,
                {} as other_copies
         FROM units u
         JOIN snapshots s ON s.unit_id = u.id
         JOIN stage_sets ss ON ss.snapshot_id = s.id
         JOIN writes w ON w.stage_set_id = ss.id
         WHERE w.volume_id = ?1 AND {}
         ORDER BY u.name",
        crate::policy::coverage::copy_count_expr(&crate::policy::coverage::CoverageQuery {
            scope: crate::policy::coverage::CoverageScope::Unit {
                id_expr: "u.id",
                current_only: false,
            },
            exclude_volume: Some("?1"),
        }),
        crate::policy::coverage::write_reaches_tape("w")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(i64, String, String, i64)> = stmt
        .query_map(params![vol_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut impacts = Vec::with_capacity(rows.len());
    for (unit_id, unit_name, unit_status, other_copies) in rows {
        let evidence =
            crate::policy::evidence::remaining_coverage_evidence(conn, unit_id, Some(vol_id))?;
        // Issue #147: the per-version rows both ADR-0008 tiers read. Derived
        // HERE rather than at each gate, so `volume retire`, `cartridge
        // retire` and `volume compact-finish` cannot come to different
        // conclusions about the same retirement -- the whole reason this
        // function is shared in the first place.
        let at_stake = crate::policy::coverage::versions_at_stake(conn, unit_id, vol_id)?;
        impacts.push(RetireImpact {
            unit_name,
            unit_status,
            other_copies,
            evidence,
            at_stake,
        });
    }
    Ok(impacts)
}

/// The open marks of the volumes about to be given up (r33 ruling 4,
/// [`crate::volume::rebuild::version_conflicts_pending`]): content a tape
/// holds that no `writes` row counts, so [`retire_impacts`] cannot see it.
/// Each is said here, once, on stderr (the impact line, which `--yes` and
/// `--json` do not silence), and returned as its Tier 2 fact and its `--json`
/// object (`version_conflicts`). With them, as a fact alone, an import not
/// settled ([`the_import_in_doubt`]) where one of the volumes counts as a
/// copy.
pub(crate) fn conflicts_given_up(
    conn: &Connection,
    vol_ids: impl IntoIterator<Item = i64>,
) -> Result<(Vec<String>, Vec<serde_json::Value>)> {
    let ids: Vec<i64> = vol_ids.into_iter().collect();
    let mut found = (Vec::new(), Vec::new());
    for id in &ids {
        for c in crate::volume::rebuild::version_conflicts_pending(conn, Some(*id))? {
            crate::progress::say(&format!("warning: {}", c.fact()));
            found.0.push(c.fact());
            found.1.push(c.json());
        }
    }
    let mut counts = false;
    for id in &ids {
        counts |= conn.query_row(
            &format!(
                "SELECT {} FROM volumes v WHERE v.id = ?1",
                crate::policy::coverage::eligible("v")
            ),
            [id],
            |r| r.get::<_, bool>(0),
        )?;
    }
    let doubt = match counts {
        true => the_import_in_doubt(conn, &ids)?,
        // No copy is given up.
        false => None,
    };
    if let Some(fact) = doubt {
        crate::progress::say(&format!("warning: {fact}"));
        found.0.push(fact);
    }
    Ok(found)
}

/// What giving up, or erasing, the volumes `ids` says of an import not
/// settled, or `None`: when a volume other than them came back with it and
/// counts as a copy, or which did is not known. A fact to show; what is
/// refused is [`refuse_last_eligible_copy`]'s.
pub(crate) fn the_import_in_doubt(conn: &Connection, ids: &[i64]) -> Result<Option<String>> {
    let marks = crate::db::marks::open(conn, None)?;
    let Some(import) = crate::db::marks::UnsettledImports::of(&marks) else {
        return Ok(None);
    };
    let others = marks.iter().any(|m| {
        m.kind == crate::db::marks::Kind::ImportReturned
            && m.counts
            && m.volume_id.is_some_and(|id| !ids.contains(&id))
    });
    Ok((others || import.not_compared()).then(|| {
        format!(
            "{}. A copy this gives up may be the last real one",
            import.fact()
        )
    }))
}

/// Whether `unit`'s version `version` still has a stage set with live
/// slices — i.e. its ciphertext is still sitting in staging.
///
/// Routed through [`crate::staging::stage_set_has_live_slices`] rather than
/// inlining the status list, so this and `stage create`'s own refusal
/// (`cli::stage.rs`) cannot drift apart; five inlined status lists is how
/// issue #96 happened.
fn version_has_live_stage_set(conn: &Connection, unit: &str, version: i64) -> Result<bool> {
    let statuses: Vec<String> = conn
        .prepare(
            "SELECT ss.status FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE u.name = ?1 AND s.version = ?2",
        )?
        .query_map(params![unit, version], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(statuses
        .iter()
        .any(|st| crate::staging::stage_set_has_live_slices(st)))
}

/// **ADR-0008 Tier 3, the retire family's absolute floor.** Refuse when
/// retiring `volume_label` would take any live version to zero copies
/// (ADR-0012, issue #147).
///
/// **This takes no `force` parameter, structurally**, and that is the
/// design, not an omission. It joins the family `src/volume/binding.rs`
/// documents — `refuse_retired`, `require_named_cartridge`,
/// `refuse_unwitnessed_displacement`, `corroborate_contact` — plus
/// `session.rs`'s `check_tape_contact`/`AlreadySealed`: a caller cannot
/// defeat any of them even by mistake, because there is no argument to
/// pass. ADR-0008 says Tier 3 conditions "must NEVER call
/// [`crate::cli::consent::confirm`]" (see that module's header); routing
/// this one through consent would itself be the bug, since `--yes` would
/// then waive a guard ADR-0008 says nothing may waive.
///
/// The three callers are `volume retire`, `cartridge retire` and
/// `volume compact-finish` — the three commands ADR-0012 names as having
/// shipped the tiers inverted. Each calls this BEFORE reaching any
/// Tier-2 prompt, so no ordering can let consent arrive first.
///
/// **A fourth caller, found later:** `cartridge mark-erased` (issue #289)
/// shipped the same inversion but was not part of ADR-0012's original
/// three — issue #147's sweep did not visit it. It now calls this too,
/// before its own Tier-2 consent branch, for the identical reason.
///
/// `act` names what the operator asked for, in the imperative
/// (`retire volume "L6-0007"`), and `volume_label` is the volume whose
/// coverage is at stake — for a cartridge those differ, and the recovery
/// commands must name the VOLUME.
///
/// Returns `Ok(())` when nothing is at stake, which is the ordinary case:
/// `impacts` carries no `at_stake` rows at all for a quarantined,
/// unsealed or already-retired volume, nor for one holding only released
/// versions.
pub(crate) fn refuse_last_eligible_copy(
    conn: &Connection,
    act: &str,
    volume_label: &str,
    impacts: &[RetireImpact],
) -> Result<()> {
    // Split by what the version is (#478, ADR-0012 item 128): a `current`
    // one has a copy to replace; one that is not is a span still in
    // progress (the floor admits a non-current version only for a range it
    // alone holds slices of), and its remedy is to finish the span.
    let mut whole: Vec<(&str, i64)> = Vec::new();
    let mut spans: Vec<(&str, i64)> = Vec::new();
    let mut in_doubt: Vec<InDoubt<'_>> = Vec::new();
    for impact in impacts {
        for version in &impact.at_stake {
            if let Some(volumes) = version.in_doubt() {
                in_doubt.push((&impact.unit_name, version.version, volumes));
            }
            if version.is_last_copy() {
                let status: String = conn.query_row(
                    "SELECT status FROM snapshots WHERE id = ?1",
                    params![version.snapshot_id],
                    |row| row.get(0),
                )?;
                let at = (impact.unit_name.as_str(), version.version);
                if status == "current" {
                    whole.push(at);
                } else {
                    spans.push(at);
                }
            }
        }
    }
    let doomed: Vec<(&str, i64)> = whole.iter().chain(&spans).copied().collect();
    if doomed.is_empty() {
        return match in_doubt.is_empty() {
            true => Ok(()),
            false => Err(refuse_for_doubt(conn, act, volume_label, &in_doubt)?),
        };
    }

    let named = doomed
        .iter()
        .map(|(unit, version)| {
            if spans.contains(&(*unit, *version)) {
                format!(
                    "unit \"{unit}\" v{version} (a span in progress: this tape holds the only \
                     copy of some of its slices)"
                )
            } else {
                format!("unit \"{unit}\" v{version}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (count, those) = if doomed.len() == 1 {
        ("1 live version".to_string(), "that version with no copy")
    } else {
        (
            format!("{} live versions", doomed.len()),
            "those versions with no copies",
        )
    };

    // One recovery line per DISTINCT unit, and one release line per
    // (unit, version): the operator has to act on each separately, and a
    // single example would leave them guessing at the rest.
    let mut units: Vec<&str> = whole.iter().map(|(unit, _)| *unit).collect();
    units.dedup();
    let copy_out = units
        .iter()
        .map(|unit| format!("    tapectl volume read-slices {unit} --from {volume_label}"))
        .collect::<Vec<_>>()
        .join("\n");
    // Issue #544 part 2 (ADR-0012 item 249): each line is the command that
    // works in this state. `snapshot mark-reclaimable` releases a version no
    // current version supersedes (precondition 1 of
    // `policy::reclaimable::assess`) only under its own `--force`, so that
    // line carries it; where a newer current version exists, the line has
    // none and the command keeps its Tier-2 question about that version.
    // The retire itself stays without a --force, as the text says.
    let mut release_lines = Vec::with_capacity(doomed.len());
    for (unit, version) in &doomed {
        let superseded: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM snapshots s JOIN units u ON u.id = s.unit_id
                             WHERE u.name = ?1 AND s.version > ?2 AND s.status = 'current')",
            params![unit, version],
            |row| row.get(0),
        )?;
        release_lines.push(if superseded {
            format!("    tapectl snapshot mark-reclaimable {unit} --version {version}")
        } else {
            format!("    tapectl snapshot mark-reclaimable {unit} --version {version} --force")
        });
    }
    let release = release_lines.join("\n");
    // Per (unit, VERSION), not per unit: the doomed version need not be the
    // newest — v2 only here while v3 sits elsewhere is a perfectly legal
    // at-stake row — and `stage create` without `--version` takes the
    // latest unstaged one, which would re-copy the version that was never
    // in danger. `snapshot create` is deliberately NOT offered as the first
    // step: under ADR-0012 it mints nothing when content is unchanged, so
    // it cannot reproduce a version the operator still has on disk.
    //
    // Split by whether the version's slices are STILL STAGED, because
    // `stage create --version` refuses exactly then ("already has a stage
    // set with live slices"). That is reachable rather than theoretical:
    // `volume write` leaves every set it writes `staged` and `stage
    // clean` is the release half, so a version written and never released
    // is still staged when this refusal fires. A recipe that hands the
    // operator a command which will be refused is not a recipe.
    let mut restage_lines: Vec<String> = Vec::new();
    let mut already_staged: Vec<String> = Vec::new();
    for (unit, version) in &whole {
        if version_has_live_stage_set(conn, unit, *version)? {
            already_staged.push(format!("unit \"{unit}\" v{version}"));
        } else {
            restage_lines.push(format!(
                "    tapectl stage create {unit} --version {version}"
            ));
        }
    }
    let restage = restage_lines.join("\n");

    // Three shapes, because the honest instruction differs and a single
    // hedged paragraph would make the operator work out which half applies
    // to them mid-incident.
    // The one copy loop (ADR-0012 item 218): init, write and full readback.
    let write_tail =
        "    tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>";
    let on_disk_branch = match (restage.is_empty(), already_staged.is_empty()) {
        // Nothing left in staging: re-stage from the source, if it is there.
        (false, true) => format!(
            "or, if the content is still on disk, stage it again — one line per version \
             at stake — and write that:\n{restage}\n{write_tail}\n"
        ),
        // Everything is still staged: the bytes are already in staging, so
        // `stage create` would be refused and re-staging is not the act.
        (true, false) => format!(
            "or skip the copy-out entirely — {} still {} slices in staging from the \
             write that put {} on this volume, so nothing needs re-staging. Write \
             what is already there:\n{write_tail}\n",
            already_staged.join(", "),
            if already_staged.len() == 1 {
                "has"
            } else {
                "have"
            },
            if already_staged.len() == 1 {
                "it"
            } else {
                "them"
            },
        ),
        // Mixed: name which half is which, then one write covers both.
        (false, false) => format!(
            "or work from what is already staged plus the rest from disk. {} still {} \
             slices in staging and {} nothing re-staged. Stage the others:\n{restage}\n\
             then one write covers both:\n{write_tail}\n",
            already_staged.join(", "),
            if already_staged.len() == 1 {
                "has"
            } else {
                "have"
            },
            if already_staged.len() == 1 {
                "needs"
            } else {
                "need"
            },
        ),
        // Only spans are at stake: no current version to copy (below).
        (true, true) => String::new(),
    };
    let copy_section = if whole.is_empty() {
        String::new()
    } else {
        format!(
            "Make another copy first, then re-run this:\n\
             {copy_out}\n    \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>\n    \
             (a blank or erased cartridge)\n\
             {on_disk_branch}\
             \n"
        )
    };
    // #478 (layout-session.md, "The plan order" and "Promotion and the
    // retire floor"): a span in progress is not a copy to replace but the
    // start of one. The next write lays out the slices the span still owes
    // first, from staging; while the copy floor asks for more than one copy,
    // those include another copy of the slices this tape alone holds.
    let span_section = if spans.is_empty() {
        String::new()
    } else {
        let named_spans = spans
            .iter()
            .map(|(unit, version)| format!("unit \"{unit}\" v{version}"))
            .collect::<Vec<_>>()
            .join(", ");
        let (is, its) = if spans.len() == 1 {
            ("is a version", "its")
        } else {
            ("are versions", "their")
        };
        format!(
            "Finish the span first: {named_spans} {is} still being written across \
             cartridges, not current until every slice is on a sealed volume, and \
             \"{volume_label}\" holds the only copy of some of {its} slices. The next write \
             takes the slices a span still owes first, from staging (it names the `volume \
             read-slices` command for a slice staging no longer has):\n    \
             tapectl volume write <OTHER-LABEL> --init --full-confirm --move-to <location>\n    \
             (a blank or erased cartridge)\n\
             then re-run this once every slice on this tape has a copy on another one. With a \
             copy floor of one copy, finishing the span leaves those slices on this tape \
             alone, and giving the version up is the way.\n\
             \n"
        )
    };

    // Issue #276: when `volume_label` itself is sealed-but-unconfirmed, the
    // cheapest correct first act is neither copying out nor releasing the
    // version — it is re-entering the readback that never completed.
    // `volume resume` either seals the tape (it then counts as a copy and
    // this refusal is re-judged from an ordinary last-copy state),
    // quarantines it (Tier 2 at most, the `volume verify` escape below), or
    // goes inconclusive again (a drive problem, said with the drive per
    // ADR-0012) — every outcome is strictly more informative than accepting
    // this refusal at face value. Additive: every existing paragraph below
    // stays, this one is prepended before them.
    let resume_para = if crate::policy::coverage::is_sealed_but_unconfirmed(conn, volume_label)? {
        format!(
            "\"{volume_label}\" IS physically sealed already — the seal marker is on the \
             tape — but its confirm readback never completed, so the catalog cannot yet \
             count it as a copy. The cheapest thing to try first is re-entering that \
             readback: `tapectl volume resume {volume_label}`. A pass makes it an ordinary \
             sealed copy and this refusal is re-evaluated from there; a quarantine (a \
             drive-proven medium fault) makes it Tier 2 at most; going inconclusive again \
             means the drive, not the tape.\n\
             \n"
        )
    } else {
        String::new()
    };

    Err(TapectlError::Other(format!(
        "cannot {act}: \"{volume_label}\" holds the LAST eligible copy of {count} \
         — {named}.\n\
         \n\
         {resume_para}\
         Going through with that leaves {those} at all: nothing else sealed, unquarantined and \
         unretired carries the content, and no recorded warehouse deposit stands in for \
         it. That is not a thinner safety margin to accept — it is the data ceasing to \
         exist, and ADR-0008 puts it in Tier 3. There is no --force for this, and --yes \
         does not reach it.\n\
         \n\
         {copy_section}\
         {span_section}\
         Or give the version up on purpose — a different statement, with its own command \
         and its own preconditions (its --force, where a line has one, is that command's \
         consent to release a unit's only current version, never this one's):\n\
         {release}\n\
         \n\
         If you are discarding this tape BECAUSE it no longer reads, say that with the drive \
         rather than with the catalog: `tapectl volume verify {volume_label}` quarantines \
         the volume when the failure PROVES the medium is bad — a checksum mismatch, or a \
         front index that disagrees with the seal, with itself or with where the data lies. \
         A quarantined volume counts \
         for nothing, and discarding it is then Tier 2 at most. If it instead reports a read \
         or transport failure the volume is left untouched on purpose (ADR-0012): that is \
         the drive talking, not the tape, so clean it, check the block size and the cabling, \
         and verify again. A catalog saying \"one copy, unverified\" is telling the truth; \
         \"no copy\" for data nobody has tried to read is not."
    )))
}

/// A version whose every other copy is in doubt: its unit, its number and
/// those volumes ([`crate::policy::coverage::VersionAtStake::in_doubt`]).
type InDoubt<'a> = (&'a str, i64, &'a [(String, String)]);

/// Volumes in doubt, each with what was said of it.
pub(crate) fn named_in_doubt(volumes: &[(String, String)]) -> String {
    volumes
        .iter()
        .map(|(label, was)| {
            format!("volume \"{label}\" ({was} in the catalog the import replaced)")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The floor's refusal while an import is not settled (the owner's ruling of
/// 2026-12-23): copies are left that count, and each rests on a volume that
/// import brought back into service. The ways out are the operator's: read
/// those tapes and settle the import, or give them up first.
fn refuse_for_doubt(
    conn: &Connection,
    act: &str,
    volume_label: &str,
    versions: &[InDoubt<'_>],
) -> Result<TapectlError> {
    let named = versions
        .iter()
        .map(|(unit, version, _)| format!("unit \"{unit}\" v{version}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut volumes: Vec<(String, String)> =
        versions.iter().flat_map(|(_, _, v)| v.to_vec()).collect();
    volumes.sort();
    volumes.dedup();
    let lines = |command: &str, tail: &str| {
        volumes
            .iter()
            .map(|(label, _)| format!("    tapectl {command} {label}{tail}\n"))
            .collect::<String>()
    };
    let marks = crate::db::marks::open(conn, None)?;
    let import = crate::db::marks::UnsettledImports::of(&marks);
    let (from, itself) = match &import {
        Some(i) => (
            format!(
                "The catalog was imported on {} from {}, and that import is not settled. ",
                i.at.get(..10).unwrap_or(&i.at),
                i.file
            ),
            i.in_doubt.iter().any(|(label, _)| label == volume_label),
        ),
        None => (String::new(), false),
    };
    // Giving the others up first leaves this one the last copy, which the
    // floor then keeps: said, so that nobody follows it to another refusal
    // by surprise. Where this volume is itself in doubt, the others would be
    // refused for this one in turn, so it is no way out at all.
    let gone = if itself {
        format!(
            "\"{volume_label}\" is one of the volumes brought back itself, so giving the \
             others up first is refused in the same words. If those tapes are gone, look for \
             the copies this catalog does not know: from each tape written since the backup \
             was made,\n    \
             tapectl catalog rebuild --from-volume --device <DEVICE> --key <KEY>\n\
             A copy found there answers this refusal. When there is no such tape, `tapectl db \
             settle-import` is your word that you have looked, and the copies are then \
             judged as this catalog has them.\n"
        )
    } else {
        format!(
            "If those tapes are gone, or bad, say so again first:\n{}\
             \"{volume_label}\" then holds the last copy, and is kept until another tape has \
             one: `tapectl catalog rebuild --from-volume` from a tape written since the backup \
             was made, or a new copy (this command says how).\n",
            lines("volume retire", "")
        )
    };
    Ok(TapectlError::Other(format!(
        "cannot {act}: every other copy of {named} is in doubt.\n\
         \n\
         {from}It brought back into service {}: each counts as a copy here, and its tape may \
         not hold what this catalog says. So \"{volume_label}\" may hold the last real copy, \
         and ADR-0008 puts giving it up in Tier 3. There is no --force for this, and --yes \
         does not reach it. Nothing was changed.\n\
         \n\
         If those tapes are there, read each one:\n{}\
         and when they pass, say that the import is settled, then run this again:\n    \
         tapectl db settle-import\n\
         \n\
         {gone}",
        named_in_doubt(&volumes),
        lines("volume verify", " --device <DEVICE>"),
    )))
}

/// **ADR-0008 Tier 2, the gate the retire family never had** (issue #147):
/// the retirement leaves a live version below its RESOLVED policy, but
/// above zero.
///
/// Returns one already-formatted fact line per shortfall, for
/// [`crate::cli::consent::confirm`] to display at the moment consent is
/// asked (ADR-0004: the one place the operator is guaranteed to read
/// them). An empty result means every version the act touches stays at or
/// above policy — no prompt, no flag, exactly as before.
///
/// Zero cannot appear here: zero-after-removal is
/// [`refuse_last_eligible_copy`]'s absolute floor, and every caller runs
/// that first. So "degraded but non-zero", ADR-0008's own words for Tier 2,
/// is a property of the ordering rather than a filter written here.
///
/// **Policy comes from the 3-level resolver** (`policy::resolve`: dotfile >
/// archive_set > defaults), never from `config.defaults` directly — a unit
/// that carries its own `min_copies` must be gated on ITS number, not on
/// the fleet default.
///
/// **Locations are judged by NAME, as `audit`, `unit mark-tape-only` and
/// `snapshot mark-reclaimable` judge them** (issue #463; ADR-0012 2026-10-07
/// items 15 and 34), asked of the present tense "after this volume is given
/// up": for each version the act consumes, the locations of the resolved
/// `copies_at` map (#493, ADR-0012 items 149 and 156: an archive set's
/// `required_locations` folded in at one copy each) where it would hold
/// fewer than their target
/// ([`short_of_copies_at`](crate::policy::coverage::short_of_copies_at), the
/// volume pretended away), and — for a tape-only unit — fewer distinct
/// places than `[defaults] min_locations`
/// ([`short_of_location_floor_excluding`](crate::policy::coverage::short_of_location_floor_excluding)).
/// A COUNT of locations is not that question: copies at `home`, `garage` and
/// `offsite`, with `offsite` the volume retired, leave two places and no
/// copy at the required name `offsite`. A map with no target and a status
/// with no place floor mean no location requirement, and silence is then
/// correct rather than a gate on a number nobody set.
///
/// For a tape-only unit the copy floor is multiplied by the one tape-only
/// rule (`policy::coverage::copy_floor`, ADR-0012 2026-10-12 item 43), and so
/// is each location's target (`coverage::location_target`); the place floor
/// is a count of distinct places, which the multiplier never raises (item
/// 46), so its fact carries no multiplier note.
///
/// An unresolvable policy PROPAGATES (issue #105's rule, applied at a
/// destructive moment): tapectl cannot say whether the retirement is within
/// policy, and quietly falling back to the weaker defaults would gate — or
/// fail to gate — against a policy the operator never chose.
pub(crate) fn below_policy_facts(
    conn: &Connection,
    config: &Config,
    impacts: &[RetireImpact],
) -> Result<Vec<String>> {
    use crate::policy::coverage;
    let mut facts = Vec::new();
    for impact in impacts {
        // Nothing at stake, or every touched version is Tier 3's business
        // already: no policy to resolve and nothing to say.
        if impact.at_stake.iter().all(|v| v.is_last_copy()) {
            continue;
        }
        let unit = queries::get_unit_by_name(conn, &impact.unit_name)?
            .ok_or_else(|| TapectlError::UnitNotFound(impact.unit_name.clone()))?;
        let policy = crate::policy::resolve(conn, config, &unit)?;
        let needed_copies = coverage::copy_floor(config, policy.copy_floor_base(), &unit.status);
        let note = coverage::tape_only_note(config, &unit.status);
        let requires = coverage::describe_targets(&policy.copies_at);
        for version in &impact.at_stake {
            if version.is_last_copy() {
                continue;
            }
            if version.copies_after < needed_copies {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with {}, below its policy of \
                     {needed_copies}{note}",
                    impact.unit_name,
                    version.version,
                    crate::render::plural(version.copies_after, "copy", "copies")
                ));
            }
            // Each version this act consumes coverage from, with the volume
            // it gives up excluded: the scope is that ONE version, because
            // the per-unit form would take the minimum over versions the act
            // never touches.
            let scope = coverage::NamedScope::Snapshot(version.snapshot_id);
            let short = coverage::short_of_copies_at(
                conn,
                config,
                scope,
                &policy,
                &unit.status,
                Some(version.volume_id),
            )?;
            let missing = coverage::locations_without_a_copy(&short);
            if !missing.is_empty() {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with no copy at required {} {} \
                     (policy requires {requires})",
                    impact.unit_name,
                    version.version,
                    if missing.len() == 1 {
                        "location"
                    } else {
                        "locations"
                    },
                    missing.join(", ")
                ));
            }
            // Locations that keep a copy but fewer than their target (a
            // tape-only unit's multiplied one, item 34, or a map's count above
            // 1, #493); a location with none is already named above.
            let partly: Vec<coverage::LocationShort> =
                short.iter().filter(|s| s.copies > 0).cloned().collect();
            if !partly.is_empty() {
                facts.push(format!(
                    "unit \"{}\" v{} would be left with {}{note} (policy requires {requires})",
                    impact.unit_name,
                    version.version,
                    coverage::describe_short_locations(&partly)
                ));
            }
            if let Some(places) = coverage::short_of_location_floor_excluding(
                conn,
                config,
                scope,
                &unit.status,
                Some(version.volume_id),
            )? {
                facts.push(format!(
                    "unit \"{}\" v{} would be left in {}, below the {} that \
                     [defaults] min_locations requires of a tape-only unit",
                    impact.unit_name,
                    version.version,
                    crate::render::plural(places.places, "location", "locations"),
                    places.floor
                ));
            }
        }
    }
    Ok(facts)
}
