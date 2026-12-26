//! The staged slices that may be the only copy of their data: a version
//! staged, with no copy in service, that may not be stageable again
//! ([`super::tenancy::why_not_staged_again`] judges that, for `key rotate`
//! and `tenant reassign` too). The one place that says so: every command
//! that unlinks a staged slice, and every text that names one which does,
//! asks [`staged_only_copies`] and prints [`OnlyCopy::sentence`].
//!
//! It says; it does not refuse. The commands that delete ask with it:
//! `unit remove` and `volume abort` have their own question, and `stage clean
//! --force` and `snapshot delete --force` ask where there is one (the owner's
//! ruling of 2026-12-25).

use rusqlite::{params, Connection};

use super::tenancy::StagedSet;
use crate::error::Result;

/// One version whose staged slices may be all there is of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlyCopy {
    pub unit: String,
    pub version: i64,
    /// Every stage set of it that is still staged.
    pub stage_sets: Vec<i64>,
    /// Why the version may not be stageable again.
    reason: String,
    /// The volume of its interrupted write, which `volume resume` continues
    /// from these slices.
    interrupted_on: Option<String>,
}

impl OnlyCopy {
    /// The volume of its interrupted write, when it has one.
    pub fn interrupted_on(&self) -> Option<&str> {
        self.interrupted_on.as_deref()
    }

    /// The command that puts the slices on a tape.
    pub fn write(&self) -> String {
        match &self.interrupted_on {
            Some(label) => format!("tapectl volume resume {}", crate::unit::shell_word(label)),
            None => "tapectl volume write <LABEL>".to_string(),
        }
    }

    /// The same, once its interrupted write is given up (`volume abort`).
    pub fn not_resumable(self) -> Self {
        OnlyCopy {
            interrupted_on: None,
            ..self
        }
    }

    /// What is so, no full stop: for a command that deletes the slices now.
    pub fn fact(&self) -> String {
        format!(
            "THE STAGED FILES MAY BE THE ONLY COPY of {} v{}: no tape in service holds it whole, \
             and {}",
            self.unit, self.version, self.reason
        )
    }

    /// [`Self::fact`] and the way on, no full stop: wherever the slices are
    /// still there to write.
    pub fn sentence(&self) -> String {
        format!(
            "{}. `{}` puts them on a tape instead",
            self.fact(),
            self.write()
        )
    }
}

/// [`OnlyCopy::sentence`] of each, for a text that goes on in one paragraph;
/// `None` where there is none.
pub fn sentences(only: &[OnlyCopy]) -> Option<String> {
    (!only.is_empty()).then(|| {
        only.iter()
            .map(OnlyCopy::sentence)
            .collect::<Vec<_>>()
            .join(". ")
    })
}

/// The versions of unit `unit_id`, oldest first, that are staged and have no
/// copy in service: with the source gone their slices are all there is of
/// that data, whatever a newer version's state is. A set stays `staged`
/// until `stage clean` releases it, and `volume write` writes every such set,
/// not the newest version's alone.
pub fn staged_unwritten(conn: &Connection, unit_id: i64) -> Result<Vec<i64>> {
    let mut versions: Vec<i64> = staged_sets(conn, Some(unit_id), None)?
        .into_iter()
        .map(|set| set.version)
        .collect();
    versions.dedup();
    Ok(versions)
}

/// The staged sets of versions with no copy in service, by unit and version.
fn staged_sets(
    conn: &Connection,
    unit_id: Option<i64>,
    version: Option<i64>,
) -> Result<Vec<StagedSet>> {
    let copies = super::coverage::copy_count_expr(&super::coverage::CoverageQuery {
        scope: super::coverage::CoverageScope::Snapshot { id_expr: "s.id" },
        exclude_volume: None,
    });
    Ok(conn
        .prepare(&format!(
            "SELECT u.name, s.version, ss.id
               FROM stage_sets ss
               JOIN snapshots s ON s.id = ss.snapshot_id
               JOIN units u ON u.id = s.unit_id
              WHERE ss.status = 'staged' AND (?1 IS NULL OR s.unit_id = ?1)
                AND (?2 IS NULL OR s.version = ?2) AND {copies} = 0
              ORDER BY u.name, s.version, ss.id"
        ))?
        .query_map(params![unit_id, version], |r| {
            Ok(StagedSet {
                unit: r.get(0)?,
                version: r.get(1)?,
                stage_set_id: r.get(2)?,
                running: false,
            })
        })?
        .collect::<std::result::Result<_, _>>()?)
}

/// The volume of an interrupted write of stage set `stage_set_id` that
/// `volume resume` can still take up: not one the catalog no longer holds as
/// a write target (retired, erased or quarantined since).
pub fn interrupted_on(conn: &Connection, stage_set_id: i64) -> Result<Option<String>> {
    let on: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT v.label, v.status, v.observed_condition
               FROM writes w JOIN volumes v ON v.id = w.volume_id
              WHERE w.stage_set_id = ?1 AND w.status = 'interrupted' ORDER BY w.id",
        )?
        .query_map(params![stage_set_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(on
        .into_iter()
        .find(|(_, status, condition)| super::coverage::is_write_target(status, condition))
        .map(|(label, ..)| label))
}

/// The versions whose staged slices may be the only copy of their data: of
/// one unit, of one version of it, or of the whole catalog. It looks at each
/// one's source folder, file by file, so call it outside any transaction.
pub fn staged_only_copies(
    conn: &Connection,
    unit_id: Option<i64>,
    version: Option<i64>,
) -> Result<Vec<OnlyCopy>> {
    let mut found: Vec<OnlyCopy> = Vec::new();
    for set in staged_sets(conn, unit_id, version)? {
        let interrupted_on = interrupted_on(conn, set.stage_set_id)?;
        if let Some(last) = found
            .last_mut()
            .filter(|o| o.unit == set.unit && o.version == set.version)
        {
            last.stage_sets.push(set.stage_set_id);
            last.interrupted_on = last.interrupted_on.take().or(interrupted_on);
            continue;
        }
        if let Some(reason) = super::tenancy::why_not_staged_again(conn, &set)? {
            found.push(OnlyCopy {
                unit: set.unit,
                version: set.version,
                stage_sets: vec![set.stage_set_id],
                reason,
                interrupted_on,
            });
        }
    }
    Ok(found)
}
