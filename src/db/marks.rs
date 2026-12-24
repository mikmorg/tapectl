//! What waits for the operator: the one reader and writer of
//! `pending_marks` (migration 002; held by `tests/marks_own_the_table.rs`).
//!
//! A mark is OPEN from the moment something raises it until something settles
//! it, and one of a kind is open for one thing at a time: the schema's index
//! holds that, so nobody works "is it still open" out of a log. `events` stays
//! the log: whoever raises or settles a mark writes its row there as before.
//!
//! What a mark MEANS now is read with the volume's state, never written back:
//! a volume given up takes its marks out of every list, and one returned to
//! service (`volume unretire`) has them again.

use rusqlite::{params, Connection};

use crate::error::Result;
use crate::policy::coverage;

/// The kinds of mark this build knows. The column has no closed list (a later
/// kind then needs no table rebuild); a kind that is not here was written by
/// a later tapectl, or by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A `db import` the operator has not settled. `subject` is its stamp,
    /// `subject_name` the file, `verdict` [`COMPARED`] or [`NOT_COMPARED`].
    Import,
    /// A volume that import brought back into service: `subject` the import's
    /// stamp, `verdict` what the catalog it replaced said of the volume.
    ImportReturned,
    /// A version a tape holds that a rebuild did not record as the catalog's:
    /// `subject` the unit's uuid and `subject_name` its name, as the tape has
    /// them; `verdict` and `detail` the rebuild's.
    VersionConflict,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Import, Kind::ImportReturned, Kind::VersionConflict];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Import => "import",
            Kind::ImportReturned => "import_returned",
            Kind::VersionConflict => "version_conflict",
        }
    }

    fn of(kind: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == kind)
    }
}

/// An [`Kind::Import`]'s verdict: what the import brought back was worked out
/// against the catalog it replaced.
pub const COMPARED: &str = "compared";
/// Nothing could be compared, so which volumes came back is not known.
pub const NOT_COMPARED: &str = "not_compared";

/// One open mark, with its volume as the catalog has it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenMark {
    pub kind: Kind,
    pub volume_id: Option<i64>,
    /// The volume's label; `None` for a mark on no volume.
    pub label: Option<String>,
    /// The volume is retired or erased ([`coverage::given_up`]).
    pub given_up: bool,
    /// The volume counts as a copy now ([`coverage::eligible`]).
    pub counts: bool,
    pub subject: String,
    pub subject_name: String,
    pub version: Option<i64>,
    pub verdict: String,
    pub detail: String,
    pub raised_at: String,
}

/// Every open mark this build knows, or those of `volume_id`, by volume and
/// then in the order raised: ONE statement, for `audit`, which reads them all
/// at once for the checks that show them.
pub fn open(conn: &Connection, volume_id: Option<i64>) -> Result<Vec<OpenMark>> {
    let scope = match volume_id {
        None => "?1 IS NULL",
        Some(_) => "m.volume_id = ?1",
    };
    // The partial index holds the open marks alone, a handful, where the
    // table keeps every one ever settled.
    let sql = format!(
        "SELECT m.kind, m.volume_id, v.label, COALESCE({given_up}, 0), COALESCE({eligible}, 0),
                m.subject, m.subject_name, m.version, m.verdict, m.detail, m.raised_at
           FROM pending_marks m INDEXED BY idx_pending_marks_volume
           LEFT JOIN volumes v ON v.id = m.volume_id
          WHERE m.settled_at IS NULL AND {scope}
          ORDER BY v.label, m.id",
        given_up = coverage::given_up("v"),
        eligible = coverage::eligible("v"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![volume_id], |r| {
            let kind: String = r.get(0)?;
            let Some(kind) = Kind::of(&kind) else {
                return Ok(None);
            };
            Ok(Some(OpenMark {
                kind,
                volume_id: r.get(1)?,
                label: r.get(2)?,
                given_up: r.get(3)?,
                counts: r.get(4)?,
                subject: r.get(5)?,
                subject_name: r.get(6)?,
                version: r.get(7)?,
                verdict: r.get(8)?,
                detail: r.get(9)?,
                raised_at: r.get(10)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().flatten().collect())
}

/// A mark to raise ([`raise`]).
#[derive(Debug, Clone, Copy)]
pub struct Raise<'a> {
    pub kind: Kind,
    pub volume_id: Option<i64>,
    pub subject: &'a str,
    pub subject_name: &'a str,
    pub version: Option<i64>,
    pub verdict: &'a str,
    pub detail: &'a str,
    /// The command that raises it.
    pub by: &'a str,
}

/// Raise `mark`, or, where the same thing is marked and open, bring that mark
/// to its verdict. Returns whether anything was written: `false` when it is
/// open with this verdict already.
pub fn raise(tx: &Connection, mark: &Raise<'_>) -> Result<bool> {
    // The conflict target spells the partial index `idx_pending_marks_open`,
    // so only the same thing, open, is brought to the new verdict.
    let written = tx.execute(
        "INSERT INTO pending_marks (kind, volume_id, subject, subject_name, version,
                                    verdict, detail, raised_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (kind, COALESCE(volume_id, 0), subject, COALESCE(version, 0))
            WHERE settled_at IS NULL
         DO UPDATE SET verdict = excluded.verdict, detail = excluded.detail
            WHERE verdict <> excluded.verdict",
        params![
            mark.kind.as_str(),
            mark.volume_id,
            mark.subject,
            mark.subject_name,
            mark.version,
            mark.verdict,
            mark.detail,
            mark.by,
        ],
    )?;
    Ok(written > 0)
}

/// Settle the open mark of `kind` on `volume_id` for `subject` and `version`,
/// as `by`'s word. Returns whether one was open.
pub fn settle(
    tx: &Connection,
    kind: Kind,
    volume_id: i64,
    subject: &str,
    version: i64,
    by: &str,
) -> Result<bool> {
    let settled = tx.execute(
        "UPDATE pending_marks SET settled_at = datetime('now'), settled_by = ?5
          WHERE settled_at IS NULL AND kind = ?1 AND volume_id = ?2
            AND subject = ?3 AND version = ?4",
        params![kind.as_str(), volume_id, subject, version, by],
    )?;
    Ok(settled > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status)
                 VALUES (1, 'V1', 'lto', 'l', 1, 'sealed'), (2, 'V2', 'lto', 'l', 1, 'retired');",
        )
        .unwrap();
        conn
    }

    fn conflict(volume_id: i64, verdict: &str) -> Raise<'_> {
        Raise {
            kind: Kind::VersionConflict,
            volume_id: Some(volume_id),
            subject: "uuid-1",
            subject_name: "photos",
            version: Some(3),
            verdict,
            detail: "why",
            by: "test",
        }
    }

    /// One thing is marked once: raising it again changes nothing, another
    /// verdict replaces the first, and settled it can be raised anew.
    #[test]
    fn a_mark_is_raised_once_brought_to_a_new_verdict_and_settled() {
        let conn = catalog();
        assert!(raise(&conn, &conflict(1, "differ")).unwrap());
        assert!(!raise(&conn, &conflict(1, "differ")).unwrap());
        assert!(raise(&conn, &conflict(1, "unknown")).unwrap());
        let marks = open(&conn, None).unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].verdict, "unknown");
        assert_eq!(marks[0].label.as_deref(), Some("V1"));

        assert!(settle(&conn, Kind::VersionConflict, 1, "uuid-1", 3, "test").unwrap());
        assert!(!settle(&conn, Kind::VersionConflict, 1, "uuid-1", 3, "test").unwrap());
        assert!(open(&conn, None).unwrap().is_empty());
        assert!(raise(&conn, &conflict(1, "unknown")).unwrap());
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_marks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 2, "the settled one stays, as what was once raised");
    }

    /// A volume's marks are its own, and what the volume is now comes with
    /// each: counting as a copy, or given up.
    #[test]
    fn a_mark_comes_with_its_volume_as_it_is_now() {
        let conn = catalog();
        raise(&conn, &conflict(1, "differ")).unwrap();
        raise(&conn, &conflict(2, "differ")).unwrap();
        let states: Vec<(Option<String>, bool, bool)> = open(&conn, None)
            .unwrap()
            .into_iter()
            .map(|m| (m.label, m.counts, m.given_up))
            .collect();
        assert_eq!(
            states,
            [
                (Some("V1".to_string()), true, false),
                (Some("V2".to_string()), false, true)
            ]
        );
        assert_eq!(open(&conn, Some(2)).unwrap().len(), 1);
    }

    /// A kind a later tapectl wrote is no reason to fail, and is not shown as
    /// one this build knows (`db fsck` names it).
    #[test]
    fn a_kind_this_build_does_not_know_is_left_alone() {
        let conn = catalog();
        conn.execute(
            "INSERT INTO pending_marks (kind, verdict, raised_by) VALUES ('later', 'x', 'y')",
            [],
        )
        .unwrap();
        assert!(open(&conn, None).unwrap().is_empty());
    }
}
