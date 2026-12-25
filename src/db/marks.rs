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
/// Nothing could be compared, the catalog replaced could not judge every
/// volume, or it had not a warehouse deposit the import counts again: what
/// came back is not known in full, or is no volume a mark names. The detail
/// says which.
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

// ── What an import leaves until it is settled ──

/// The record of one `db import`, written into the catalog it puts in place:
/// its `events` row's `details`, and what its marks are made from
/// ([`record_import`]). Migration 002 reads the same JSON, for an import of a
/// schema 1 backup, which has no table to mark.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportRecord {
    /// The catalog it replaced could say of every volume whether it had been
    /// given up, and had every deposit, so `returned` is all of what came
    /// back. Where not, `returned` is what was found all the same, and
    /// `detail` says the rest.
    pub compared: bool,
    /// One sentence for the operator: where the replaced catalog is.
    pub detail: String,
    /// The newest event of the catalog imported, and of the one replaced.
    #[serde(default)]
    pub newest_record: Option<String>,
    #[serde(default)]
    pub replaced_newest_record: Option<String>,
    #[serde(default)]
    pub returned: Vec<ReturnedVolume>,
}

/// A volume an import brought back into service.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReturnedVolume {
    /// Its row in the catalog imported.
    pub volume_id: i64,
    pub label: String,
    /// What the replaced catalog said of it: `retired`, `erased` or
    /// `quarantined`.
    pub was: String,
}

/// The `events.action` of an import (entity `catalog`; `field` its stamp,
/// `new_value` the file, `details` an [`ImportRecord`]).
pub const IMPORT_EVENT: &str = "db_import";
/// The `events.action` of the operator's settling it (`field` its stamp).
pub const IMPORT_SETTLED_EVENT: &str = "db_import_settled";

/// Whether `conn`'s catalog has the table: schema 2 or later. An import
/// writes into, and reads, a catalog it must not migrate.
fn has_the_table(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT user_version >= 2 FROM pragma_user_version",
        [],
        |r| r.get(0),
    )?)
}

/// Record the import `stamp` of `file` in the catalog about to take the live
/// one's place: its event, and, where the catalog has the table, its marks.
/// A schema 1 catalog gets the event alone; the open that migrates it raises
/// the marks from that row.
pub fn record_import(
    tx: &Connection,
    stamp: &str,
    file: &str,
    record: &ImportRecord,
) -> Result<()> {
    let details = serde_json::to_string(record)
        .map_err(|e| crate::error::TapectlError::Other(format!("the import's record: {e}")))?;
    crate::db::events::log_event(
        tx,
        "catalog",
        0,
        None,
        IMPORT_EVENT,
        Some(stamp),
        None,
        Some(file),
        Some(&details),
        None,
    )?;
    if !has_the_table(tx)? {
        return Ok(());
    }
    const BY: &str = "db import";
    raise(
        tx,
        &Raise {
            kind: Kind::Import,
            volume_id: None,
            subject: stamp,
            subject_name: file,
            version: None,
            verdict: if record.compared {
                COMPARED
            } else {
                NOT_COMPARED
            },
            detail: &record.detail,
            by: BY,
        },
    )?;
    for v in &record.returned {
        raise(
            tx,
            &Raise {
                kind: Kind::ImportReturned,
                volume_id: Some(v.volume_id),
                subject: stamp,
                subject_name: file,
                version: None,
                verdict: &v.was,
                detail: "",
                by: BY,
            },
        )?;
    }
    Ok(())
}

/// What imports not settled leave in doubt in a catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportDoubt {
    /// The volumes brought back, given up since or not: the row's id and
    /// what the replaced catalog said of it.
    pub returned: Vec<(i64, String)>,
    /// One of them was not compared in full with the catalog it replaced.
    pub not_compared: bool,
}

/// What the imports of `conn`'s catalog leave in doubt, for the import that
/// replaces that catalog in its turn: the doubt is not answered by importing
/// again. Reads a schema 1 catalog too, from its events.
pub fn import_doubt(conn: &Connection) -> Result<ImportDoubt> {
    let mut doubt = ImportDoubt::default();
    if has_the_table(conn)? {
        for mark in open(conn, None)? {
            match (mark.kind, mark.volume_id) {
                (Kind::Import, _) => doubt.not_compared |= mark.verdict == NOT_COMPARED,
                (Kind::ImportReturned, Some(id)) => doubt.returned.push((id, mark.verdict)),
                _ => {}
            }
        }
        return Ok(doubt);
    }
    let mut stmt = conn.prepare(
        "SELECT COALESCE(details, '') FROM events
          WHERE entity_type = 'catalog' AND action = ?1 ORDER BY id",
    )?;
    let records = stmt
        .query_map([IMPORT_EVENT], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for record in records {
        if let Ok(record) = serde_json::from_str::<ImportRecord>(&record) {
            doubt.not_compared |= !record.compared;
            doubt
                .returned
                .extend(record.returned.into_iter().map(|v| (v.volume_id, v.was)));
        }
    }
    Ok(doubt)
}

/// What is contradictory in the open marks themselves, for `db fsck`: a kind
/// this build does not know, which no command of it shows or settles, and a
/// volume marked by an import that is not open, which the floor would go on
/// holding in doubt with no import to settle. `None` where the catalog has
/// no such table yet (schema 1).
pub fn contradictions(conn: &Connection) -> Result<Option<Vec<String>>> {
    if !has_the_table(conn)? {
        return Ok(None);
    }
    let known = Kind::ALL
        .iter()
        .map(|k| format!("'{}'", k.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT 'a pending mark of a kind this tapectl does not know (' || quote(m.kind) || ')'
                || CASE WHEN v.label IS NULL THEN '' ELSE ' on volume ' || v.label END
           FROM pending_marks m LEFT JOIN volumes v ON v.id = m.volume_id
          WHERE m.settled_at IS NULL AND m.kind NOT IN ({known})
         UNION ALL
         SELECT 'volume ' || COALESCE(v.label, '?') || ' is marked as brought back by an import \
                of ' || quote(m.subject_name) || ' that is not itself open'
           FROM pending_marks m LEFT JOIN volumes v ON v.id = m.volume_id
          WHERE m.settled_at IS NULL AND m.kind = '{returned}'
            AND NOT EXISTS (SELECT 1 FROM pending_marks i
                             WHERE i.kind = '{import}' AND i.subject = m.subject
                               AND i.settled_at IS NULL)",
        returned = Kind::ImportReturned.as_str(),
        import = Kind::Import.as_str(),
    );
    let mut stmt = conn.prepare(&sql)?;
    let found = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(found))
}

/// A SQL text: what the catalog an import replaced said of the volume
/// `volume_id_expr` (`retired`, `erased`, `quarantined`) which that import
/// brought back into service, while it is not settled; NULL for any other
/// volume. Such a tape may not hold what the catalog says. Whether it counts as a copy at all is
/// [`coverage::eligible`]'s to say, and it does; only the last-copy floor
/// asks this one ([`coverage::versions_at_stake`]).
pub fn brought_back(volume_id_expr: &str) -> String {
    format!(
        "(SELECT pm.verdict FROM pending_marks pm
           WHERE pm.volume_id = {volume_id_expr} AND pm.settled_at IS NULL
             AND pm.kind = '{}' ORDER BY pm.id DESC LIMIT 1)",
        Kind::ImportReturned.as_str()
    )
}

/// What comes before anything else once a backup is the catalog.
pub const REBUILD_FIRST: &str = "rebuild from each tape written since the backup was made \
     (`tapectl catalog rebuild --from-volume --device <DEVICE> --key <KEY>`)";

/// The imports not settled, and what they leave in doubt now: the words of
/// `audit`, `status` and the commands that give a tape up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsettledImports {
    /// The newest one's date (UTC time) and file, and how many there are.
    pub at: String,
    pub file: String,
    pub count: usize,
    /// Each one's `(raised_at, file, compared, detail)`, oldest first.
    pub each: Vec<(String, String, bool, String)>,
    /// The volumes brought back that still count as copies, each with what
    /// the replaced catalog said of it, by label. One given up or
    /// quarantined again is no longer in doubt, and is not here.
    pub in_doubt: Vec<(String, String)>,
}

impl UnsettledImports {
    /// Out of the open marks ([`open`]); `None` when no import is open.
    pub fn of(marks: &[OpenMark]) -> Option<UnsettledImports> {
        let mut imports: Vec<&OpenMark> = marks.iter().filter(|m| m.kind == Kind::Import).collect();
        imports.sort_by(|a, b| a.raised_at.cmp(&b.raised_at));
        let newest = imports.last()?;
        let mut in_doubt: Vec<(String, String)> = marks
            .iter()
            .filter(|m| m.kind == Kind::ImportReturned && m.counts)
            .filter_map(|m| Some((m.label.clone()?, m.verdict.clone())))
            .collect();
        in_doubt.sort();
        in_doubt.dedup_by(|a, b| a.0 == b.0);
        Some(UnsettledImports {
            at: newest.raised_at.clone(),
            file: newest.subject_name.clone(),
            count: imports.len(),
            each: imports
                .iter()
                .map(|m| {
                    (
                        m.raised_at.clone(),
                        m.subject_name.clone(),
                        m.verdict != NOT_COMPARED,
                        m.detail.clone(),
                    )
                })
                .collect(),
            in_doubt,
        })
    }

    /// Whether what came back is more than the volumes in doubt: which
    /// volumes did is not fully known, or a removed deposit did.
    pub fn not_compared(&self) -> bool {
        self.each.iter().any(|(_, _, compared, _)| !compared)
    }

    /// The volumes in doubt, each with what was said of it.
    pub fn volumes(&self) -> String {
        self.in_doubt
            .iter()
            .map(|(label, was)| format!("\"{label}\" ({was})"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// How to settle it. The rebuilds come first, also where no volume came
    /// back: until the tapes written since are in the catalog, the next
    /// `snapshot create` of a unit on one takes a version number that tape
    /// already holds.
    pub fn way_on(&self) -> String {
        let first = match self.in_doubt.first() {
            Some((label, _)) => format!(
                "read each tape that came back (`tapectl volume verify {label} --device \
                 <DEVICE>`) or give it up again (`tapectl volume retire {label}`), {}then: ",
                match self.not_compared() {
                    true =>
                        "look for what else was retired, erased or quarantined since the backup \
                         was made, or removed from a warehouse, in your own record, and say it \
                         again (`tapectl volume retire <LABEL>`, `tapectl volume deposit remove \
                         <LABEL> --from <PLACE>`), ",
                    false => "",
                }
            ),
            None if self.not_compared() => "look for what was retired, erased or quarantined \
                since the backup was made, or removed from a warehouse, in your own record, and \
                say it again (`tapectl volume retire <LABEL>`, `tapectl volume deposit remove \
                <LABEL> --from <PLACE>`), then: "
                .to_string(),
            None => "then: ".to_string(),
        };
        format!("{REBUILD_FIRST}, {first}tapectl db settle-import")
    }

    /// What stands, in one sentence with no end mark.
    pub fn fact(&self) -> String {
        let date = self.at.get(..10).unwrap_or(&self.at);
        let earlier = match self.count {
            1 => String::new(),
            n => format!(
                " (and {} before it)",
                crate::render::plural(n as i64 - 1, "import", "imports")
            ),
        };
        let mut said = format!(
            "the catalog was imported on {date} from {}{earlier} and the import is not settled",
            self.file
        );
        if !self.in_doubt.is_empty() {
            let one = self.in_doubt.len() == 1;
            said.push_str(&format!(
                ": the catalog it replaced had {} out of service; here {}, and may not hold \
                 what this catalog says",
                self.volumes(),
                if one {
                    "it counts as a copy"
                } else {
                    "they count as copies"
                }
            ));
        }
        if self.not_compared() {
            said.push_str(match self.in_doubt.is_empty() {
                true => ": what it brought back into service may be no copy any more",
                false => "; and what else it brought back into service may be no copy any more",
            });
            let details: Vec<&str> = self
                .each
                .iter()
                .filter(|(_, _, compared, detail)| !compared && !detail.is_empty())
                .map(|(.., detail)| detail.as_str())
                .collect();
            if !details.is_empty() {
                said.push_str(&format!(" ({})", details.join("; ")));
            }
        }
        if self.in_doubt.is_empty() && !self.not_compared() {
            said.push_str(": no volume it brought back into service counts as a copy now");
        }
        said
    }
}

/// Settle every open import and the volumes marked with it, on the
/// operator's word, and log each. Returns how many imports were open.
pub fn settle_imports(tx: &Connection) -> Result<usize> {
    let imports: Vec<OpenMark> = open(tx, None)?
        .into_iter()
        .filter(|m| m.kind == Kind::Import)
        .collect();
    tx.execute(
        "UPDATE pending_marks SET settled_at = datetime('now'), settled_by = 'operator'
          WHERE settled_at IS NULL AND kind IN (?1, ?2)",
        params![Kind::Import.as_str(), Kind::ImportReturned.as_str()],
    )?;
    for import in &imports {
        crate::db::events::log_event(
            tx,
            "catalog",
            0,
            None,
            IMPORT_SETTLED_EVENT,
            Some(&import.subject),
            None,
            Some(&import.subject_name),
            None,
            None,
        )?;
    }
    Ok(imports.len())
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
