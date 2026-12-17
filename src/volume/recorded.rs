//! What the catalog records of a volume's writes, for the reports that
//! print it (`cli/volume.rs`, `cli/collection.rs`). Moved unchanged out of
//! `volume/write.rs` (finding A5).

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::policy::coverage;
use crate::progress;

use super::write::slice_range;

/// How a volume's tape ended, as the catalog records it (#420): what
/// `volume write --json` reports once the write returned `Ok`. From 1.7.0
/// (#478) also what the write left of a span: the units it holds as a range,
/// the staged units it did not put on the tape, and the whole copies across
/// tapes it completed. Read before the staging release.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecordedEnding {
    /// `volumes.ended_after`: the short seal's K, `None` on a full seal.
    pub ended_after: Option<i64>,
    /// The units whose `writes` rows on the volume are `range`, in plan
    /// order, with their slices ([`recorded_ranges`]).
    pub range_units: Vec<RecordedRange>,
    /// The staged units with no write on the volume ([`waiting_units`]): a
    /// span tape's deferred units, which wait for the next tape.
    pub deferred_units: Vec<String>,
    /// The whole copies across tapes a range on the volume completes, to be
    /// kept together ([`keep_together`], ADR-0012 item 134).
    pub keep_together: Vec<KeepTogether>,
}

impl RecordedEnding {
    /// `"short"` or `"full"`.
    pub fn kind(&self) -> &'static str {
        if self.ended_after.is_some() {
            "short"
        } else {
            "full"
        }
    }
}

/// [`RecordedEnding`] of the volume labelled `label`.
pub fn recorded_ending(conn: &Connection, label: &str) -> Result<RecordedEnding> {
    let ended_after: Option<i64> = conn
        .query_row(
            "SELECT ended_after FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(RecordedEnding {
        ended_after,
        range_units: recorded_ranges(conn, label)?,
        deferred_units: waiting_units(conn, label)?,
        keep_together: keep_together(conn, label)?,
    })
}

/// What a sealed and confirmed volume holds, for the summary a copy ends
/// with (ADR-0012 item 216): read from the catalog once the write returned
/// `Ok`, never from the session that wrote it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CopySummary {
    /// The units with a `completed` write or a `range` on the volume.
    pub units: i64,
    /// The slices written there (`write_positions` `written`).
    pub slices: i64,
    /// Those slices' bytes on tape (their encrypted sizes): the bytes the
    /// write put on tape, the files around them aside.
    pub bytes: i64,
    /// The newest passing readback's kind, `"full"` or `"quick"` (the tier
    /// the confirm ran, which a refusal under Logical Block Protection raises
    /// to full, ADR-0012 item 186); `None` when none is recorded.
    pub readback: Option<String>,
}

impl CopySummary {
    /// `sealed and confirmed: 4 units, 12 slices, 3.2 GiB; full readback
    /// passed`, every data size in binary units as everywhere else.
    pub fn line(&self) -> String {
        let readback = match self.readback.as_deref() {
            Some(kind) => format!("{kind} readback passed"),
            None => "readback passed".to_string(),
        };
        format!(
            "sealed and confirmed: {}, {}, {}; {readback}",
            crate::render::plural(self.units, "unit", "units"),
            crate::render::plural(self.slices, "slice", "slices"),
            progress::format_bytes(self.bytes.max(0) as u64),
        )
    }
}

/// [`CopySummary`] of the volume labelled `label`: three statements.
pub fn copy_summary(conn: &Connection, label: &str) -> Result<CopySummary> {
    let units: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(DISTINCT sn.unit_id) FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_sets ss ON ss.id = w.stage_set_id
           JOIN snapshots sn ON sn.id = ss.snapshot_id
          WHERE v.label = ?1 AND {holds_w}",
            holds_w = crate::policy::coverage::holds_slices("w")
        ),
        params![label],
        |r| r.get(0),
    )?;
    let (slices, bytes): (i64, i64) = conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(sl.encrypted_bytes), 0) FROM write_positions wp
           JOIN writes w ON w.id = wp.write_id
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_slices sl ON sl.id = wp.stage_slice_id
          WHERE v.label = ?1 AND {holds_w} AND wp.status = 'written'",
            holds_w = crate::policy::coverage::holds_slices("w")
        ),
        params![label],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let readback: Option<String> = conn
        .query_row(
            "SELECT vs.verify_type FROM verification_sessions vs
               JOIN volumes v ON v.id = vs.volume_id
              WHERE v.label = ?1 AND vs.outcome = 'passed'
              ORDER BY vs.id DESC LIMIT 1",
            params![label],
            |r| r.get(0),
        )
        .optional()?;
    Ok(CopySummary {
        units,
        slices,
        bytes,
        readback,
    })
}

/// The units a write of the volume labelled `label` was planned to carry:
/// those with a `completed` or `range` write on it, in id order. A range is
/// still owed the rest of its slices, so the next command a write ends with
/// judges it too (ADR-0012 item 216).
pub fn units_planned_onto(conn: &Connection, label: &str) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT sn.unit_id FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_sets ss ON ss.id = w.stage_set_id
           JOIN snapshots sn ON sn.id = ss.snapshot_id
          WHERE v.label = ?1 AND {holds_w}
          ORDER BY sn.unit_id",
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let ids = stmt
        .query_map(params![label], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// A unit a volume holds as a range (#478, `writes.status = 'range'`): the
/// first and last of its stage set's slices `written` there, by slice number.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecordedRange {
    pub unit: String,
    pub version: i64,
    pub first_slice: i64,
    pub last_slice: i64,
}

impl RecordedRange {
    /// `"b" v1 (slices 1-2)`, or `(slice 3)` for a range of one.
    pub fn describe(&self) -> String {
        format!(
            "\"{}\" v{} ({})",
            self.unit,
            self.version,
            slice_range(self.first_slice, self.last_slice)
        )
    }
}

/// One volume of a whole copy held across tapes, with the range it holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CopyTape {
    pub label: String,
    pub first_slice: i64,
    pub last_slice: i64,
}

/// A whole copy of a spanning version held across tapes, which this volume's
/// range completes (ADR-0012 item 134, "keep these together"): the tapes in
/// slice order, each with its range. Together they are one copy, and its
/// restore needs every one of them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct KeepTogether {
    pub unit: String,
    pub version: i64,
    pub tapes: Vec<CopyTape>,
}

impl KeepTogether {
    /// What the write tells the operator (item 134).
    pub fn describe(&self) -> String {
        let tapes: Vec<String> = self
            .tapes
            .iter()
            .map(|t| format!("{} ({})", t.label, slice_range(t.first_slice, t.last_slice)))
            .collect();
        let tapes = match tapes.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => tapes.join(""),
        };
        format!(
            "keep these together: \"{}\" v{} is whole across {tapes}. Together these tapes are \
             one copy of it, and restoring it needs every one of them (ADR-0012 item 134)",
            self.unit, self.version
        )
    }
}

/// The units the volume labelled `label` holds as a range, in plan order,
/// each with the first and last of its slices `written` there.
pub fn recorded_ranges(conn: &Connection, label: &str) -> Result<Vec<RecordedRange>> {
    Ok(conn
        .prepare(
            "SELECT u.name, s.version,
                    MIN(sl.slice_number), MAX(sl.slice_number)
             FROM writes w
             JOIN volumes v ON v.id = w.volume_id
             JOIN stage_sets ss ON ss.id = w.stage_set_id
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             JOIN write_positions wp ON wp.write_id = w.id AND wp.status = 'written'
             JOIN stage_slices sl ON sl.id = wp.stage_slice_id
             WHERE v.label = ?1 AND w.status = 'range'
             GROUP BY w.id
             ORDER BY w.id",
        )?
        .query_map(params![label], |r| {
            Ok(RecordedRange {
                unit: r.get(0)?,
                version: r.get(1)?,
                first_slice: r.get(2)?,
                last_slice: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Every whole copy across tapes that a range on the volume labelled
/// `label` makes up with ranges on other eligible volumes (ADR-0012 item
/// 134): for each range of the volume, the chain of ranges of the same stage
/// set that follow one another, `first == previous last + 1`, from slice 1
/// to the set's last slice. A volume holds one unbroken range of a set
/// (item 122), and a span's owed run begins where the range before it ended,
/// so the tapes of one copy chain exactly. Where two ranges could follow,
/// the one written first is taken. Empty when no range of the volume
/// completes a copy yet (the first tape of a span), and for a `completed`
/// write, which is a whole copy on one tape.
pub fn keep_together(conn: &Connection, label: &str) -> Result<Vec<KeepTogether>> {
    let mine: Vec<(i64, String, i64, i64)> = conn
        .prepare(
            "SELECT w.stage_set_id, u.name, s.version,
                    (SELECT COUNT(*) FROM stage_slices sl WHERE sl.stage_set_id = w.stage_set_id)
             FROM writes w
             JOIN volumes v ON v.id = w.volume_id
             JOIN stage_sets ss ON ss.id = w.stage_set_id
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE v.label = ?1 AND w.status = 'range'
             ORDER BY w.id",
        )?
        .query_map(params![label], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut copies = Vec::new();
    for (stage_set_id, unit, version, slices) in mine {
        // Every range of the set on an eligible volume, this one included
        // (sealed by the confirm that ran), in the order they were written.
        let ranges: Vec<CopyTape> = conn
            .prepare(&format!(
                "SELECT v.label, MIN(sl.slice_number), MAX(sl.slice_number)
                 FROM writes w
                 JOIN volumes v ON v.id = w.volume_id
                 JOIN write_positions wp ON wp.write_id = w.id AND wp.status = 'written'
                 JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                 WHERE w.stage_set_id = ?1 AND w.status = 'range' AND {}
                 GROUP BY w.id
                 ORDER BY w.id",
                coverage::eligible("v")
            ))?
            .query_map(params![stage_set_id], |r| {
                Ok(CopyTape {
                    label: r.get(0)?,
                    first_slice: r.get(1)?,
                    last_slice: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some(this) = ranges.iter().find(|r| r.label == label) else {
            continue;
        };
        let mut chain = vec![this.clone()];
        while chain[0].first_slice > 1 {
            let want = chain[0].first_slice - 1;
            match ranges
                .iter()
                .find(|r| r.last_slice == want && !chain.iter().any(|c| c.label == r.label))
            {
                Some(before) => chain.insert(0, before.clone()),
                None => break,
            }
        }
        while chain[chain.len() - 1].last_slice < slices {
            let want = chain[chain.len() - 1].last_slice + 1;
            match ranges
                .iter()
                .find(|r| r.first_slice == want && !chain.iter().any(|c| c.label == r.label))
            {
                Some(after) => chain.push(after.clone()),
                None => break,
            }
        }
        let whole = chain[0].first_slice == 1 && chain[chain.len() - 1].last_slice == slices;
        if whole && chain.len() > 1 {
            copies.push(KeepTogether {
                unit,
                version,
                tapes: chain,
            });
        }
    }
    Ok(copies)
}

/// The staged sets with no write on the volume labelled `label`, by unit
/// name: after a write of every staged set, the units it did not put on the
/// tape, which wait for the next one (a span tape's deferred units,
/// `layout-session.md` "The plan order"). Read before the staging release.
pub fn waiting_units(conn: &Connection, label: &str) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT DISTINCT u.name FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id
             WHERE ss.status = 'staged'
               AND NOT EXISTS (SELECT 1 FROM writes w JOIN volumes v ON v.id = w.volume_id
                                WHERE w.stage_set_id = ss.id AND v.label = ?1)
             ORDER BY u.name",
        )?
        .query_map(params![label], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0012 item 216: what a sealed and confirmed volume holds, for the
    /// summary a copy ends with. A unit written whole and a unit's range
    /// both count as units on it; only the slices `written` there count, at
    /// their bytes on tape; the readback is the newest that passed, and a
    /// cut unit is planned onto the volume without being on it.
    #[test]
    fn the_copy_summary_counts_what_the_volume_holds() {
        use crate::staging::release::fixtures::{
            add_write, range_on, sealed_short_without, staged_span, staged_version, tenant, unit,
        };
        let conn = crate::db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let t = tenant(&conn);
        let a = unit(&conn, t, "a");
        let b = unit(&conn, t, "b");
        let c = unit(&conn, t, "c");
        let (whole, _) = staged_span(&conn, a, 1, "current", dir.path(), 2);
        add_write(&conn, &whole, "V-SUM", "sealed", "completed");
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
             SELECT (SELECT MAX(id) FROM writes), id, CAST(10 + slice_number AS TEXT), 'written'
               FROM stage_slices WHERE stage_set_id = ?1",
            params![whole.stage_set_id],
        )
        .unwrap();
        let (span, _) = staged_span(&conn, b, 1, "staged", dir.path(), 3);
        range_on(&conn, &span, "V-SUM", 1..=1);
        let cut = staged_version(&conn, c, 1, "staged", dir.path(), 0);
        sealed_short_without(&conn, &cut, "V-SUM", 13);
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, verify_type, outcome)
             SELECT id, 'full', 'passed' FROM volumes WHERE label = 'V-SUM'",
            [],
        )
        .unwrap();

        let summary = copy_summary(&conn, "V-SUM").unwrap();
        assert_eq!(
            summary,
            CopySummary {
                units: 2,
                slices: 3,
                bytes: 3 * 19,
                readback: Some("full".into()),
            }
        );
        assert_eq!(
            summary.line(),
            "sealed and confirmed: 2 units, 3 slices, 57 B; full readback passed"
        );
        let quick = CopySummary {
            units: 1,
            slices: 1,
            bytes: 13_210_000_000,
            readback: Some("quick".into()),
        };
        assert_eq!(
            quick.line(),
            "sealed and confirmed: 1 unit, 1 slice, 12.3 GiB; quick readback passed"
        );
        assert_eq!(
            units_planned_onto(&conn, "V-SUM").unwrap(),
            [a, b],
            "c was planned and not written: no row"
        );
        let _ = c;
        assert_eq!(copy_summary(&conn, "V-NONE").unwrap().units, 0);
    }
}
