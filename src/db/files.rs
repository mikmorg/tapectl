//! Per-file data: `paths` and `file_versions` (issue #380 option A, issue
//! #381; ADR-0012 amendment 2026-10-06, item 7).
//!
//! A path is stored once per unit (`paths`, searched through `paths_fts`),
//! and each version holds a narrow membership row per path
//! (`file_versions`, keyed `(snapshot_id, path_id)`): its kind, size, mtime,
//! sha256 as 32 raw bytes and, for a symlink, its target. The baseline
//! schema holds the shape; this module is the one place that writes it and
//! that converts between it and the text the rest of tapectl speaks (hex
//! hashes, RFC 3339 mtimes, the walk's `file_type` names).
//!
//! The file table (`stage_files`) and the tar stream are the authority for
//! permissions, owners, xattrs, ACLs, device numbers and hard links; none of them enter this database.

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{params, Connection};

use crate::error::{Result, TapectlError};

/// The join every per-file query reads through: a version's membership rows
/// with their paths. `fv` and `p` are the aliases the callers use.
pub const VERSION_FILES: &str = "file_versions fv JOIN paths p ON p.id = fv.path_id";

/// What a walked entry is (`file_versions.kind`). The numbers are the
/// column's CHECK; the names are the walk's and the old `files.file_type`'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Dir,
    Regular,
    Symlink,
    /// FIFO, socket, block or character device.
    Special,
}

impl FileKind {
    /// The stored value.
    pub fn code(self) -> i64 {
        match self {
            FileKind::Dir => 0,
            FileKind::Regular => 1,
            FileKind::Symlink => 2,
            FileKind::Special => 3,
        }
    }

    pub fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(FileKind::Dir),
            1 => Some(FileKind::Regular),
            2 => Some(FileKind::Symlink),
            3 => Some(FileKind::Special),
            _ => None,
        }
    }

    /// The walk's name for it: `dir`, `regular`, `symlink`, `special`.
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Dir => "dir",
            FileKind::Regular => "regular",
            FileKind::Symlink => "symlink",
            FileKind::Special => "special",
        }
    }

    /// The inverse of [`FileKind::as_str`].
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "dir" => Some(FileKind::Dir),
            "regular" => Some(FileKind::Regular),
            "symlink" => Some(FileKind::Symlink),
            "special" => Some(FileKind::Special),
            _ => None,
        }
    }

    pub fn is_dir(self) -> bool {
        self == FileKind::Dir
    }
}

impl ToSql for FileKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.code()))
    }
}

impl FromSql for FileKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let code = value.as_i64()?;
        FileKind::from_code(code).ok_or(FromSqlError::OutOfRange(code))
    }
}

/// One entry of a version, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub kind: FileKind,
    pub size_bytes: i64,
    /// Unix time in nanoseconds, UTC.
    pub mtime_ns: Option<i64>,
    pub sha256: Option<[u8; 32]>,
    pub link_target: Option<String>,
}

/// 64 lowercase hex characters -> 32 bytes. Anything else is refused: a hash
/// that could not come back as the same text is not stored.
pub fn sha256_from_hex(hex: &str) -> Result<[u8; 32]> {
    let bad = || {
        TapectlError::Other(format!(
            "not a sha256 (64 lowercase hex characters): {hex:?}"
        ))
    };
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(bad());
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        out[i] = (nibble(pair[0]).ok_or_else(bad)? << 4) | nibble(pair[1]).ok_or_else(bad)?;
    }
    Ok(out)
}

/// 32 bytes -> 64 lowercase hex characters, the spelling every hash in
/// tapectl's output and on tape uses.
pub fn sha256_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// A `file_versions.sha256` column read back as hex. The column's CHECK
/// admits only NULL or 32 bytes.
pub fn sha256_column(value: Option<Vec<u8>>) -> Option<String> {
    value.map(|b| sha256_to_hex(&b))
}

const SECOND: i64 = 1_000_000_000;

/// A file's `mtime_ns`, as both walks record it: to the nanosecond, so that
/// an edit in the second of the snapshot is seen. `None` for a time no
/// nanosecond count in an i64 holds (before 1677-09-21 or after 2262-04-11).
///
/// tapectl 2.4.0 and before recorded whole seconds, so what is read back is
/// compared by [`mtime_agrees`], never by `==`.
pub fn mtime_ns_of(meta: &std::fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    meta.mtime()
        .checked_mul(SECOND)?
        .checked_add(meta.mtime_nsec())
}

/// Whether two recorded or walked mtimes are the same file time: equal, or
/// one of them a whole second and the other inside it. A version recorded by
/// tapectl 2.4.0 or before, and the tapes it wrote, have whole seconds, and
/// the file they are of has not changed since.
///
/// What that costs: a file whose time IS a whole second (an archive's
/// member, a copy made by a tool that drops the fraction) and is edited in
/// that very second still agrees, as every file did before.
///
/// [`mtime_agrees_sql`] is the same rule in SQL.
pub fn mtime_agrees(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a == b
                || (a % SECOND == 0 && a.div_euclid(SECOND) == b.div_euclid(SECOND))
                || (b % SECOND == 0 && a.div_euclid(SECOND) == b.div_euclid(SECOND))
        }
        (None, None) => true,
        _ => false,
    }
}

/// [`mtime_agrees`] of two columns, a SQL boolean and never NULL.
fn mtime_agrees_sql(a: &str, b: &str) -> String {
    let in_the_second_of = |whole: &str, other: &str| {
        format!("({whole} % {SECOND} = 0 AND {other} >= {whole} AND {other} - {whole} < {SECOND})")
    };
    format!(
        "({a} IS {b} OR COALESCE({} OR {}, 0))",
        in_the_second_of(a, b),
        in_the_second_of(b, a)
    )
}

/// Whole seconds since the epoch -> `mtime_ns`, as 2.4.0 and before recorded
/// every file's.
#[cfg(test)]
pub(crate) fn mtime_ns_from_secs(secs: i64) -> Option<i64> {
    secs.checked_mul(SECOND)
}

/// `mtime_ns` -> the RFC 3339 text tapectl has always shown and the on-tape
/// `catalog.db` carries (`2026-09-01T12:00:00+00:00` for a whole second,
/// with the fraction for any other).
pub fn mtime_ns_to_rfc3339(ns: i64) -> Option<String> {
    let secs = ns.div_euclid(1_000_000_000);
    let nanos = ns.rem_euclid(1_000_000_000) as u32;
    chrono::DateTime::from_timestamp(secs, nanos).map(|dt| dt.to_rfc3339())
}

/// The inverse of [`mtime_ns_to_rfc3339`], for text read off a tape. Refused
/// unless it is exactly what the walk writes for some time: the on-tape
/// value is what the walk wrote, and a value that would come back different
/// is not one tapectl wrote.
///
/// `Ok(None)` for a time the walk spelled before migration 030 but that no
/// nanosecond count in an i64 holds (before 1677-09-21 or after 2262-04-11):
/// the walk records no mtime for such a file now ([`mtime_ns_of`]),
/// so `None` is what a fresh walk of the same file gives, and a DR rebuild
/// must not fail over one far-off timestamp.
#[cfg(test)]
pub fn mtime_ns_from_rfc3339(text: &str) -> Result<Option<i64>> {
    let bad = || {
        TapectlError::Other(format!(
            "not a modified_at tapectl writes (YYYY-MM-DDTHH:MM:SS+00:00): {text:?}"
        ))
    };
    let dt = chrono::DateTime::parse_from_rfc3339(text).map_err(|_| bad())?;
    let spelled = chrono::DateTime::from_timestamp(dt.timestamp(), dt.timestamp_subsec_nanos())
        .map(|utc| utc.to_rfc3339());
    if spelled.as_deref() != Some(text) {
        return Err(bad());
    }
    Ok(dt.timestamp_nanos_opt())
}

/// The unit a version belongs to.
fn unit_of(conn: &Connection, snapshot_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT unit_id FROM snapshots WHERE id = ?1",
        params![snapshot_id],
        |r| r.get(0),
    )?)
}

/// Write `entries` as `snapshot_id`'s file list, interning each path under
/// the version's unit. A (version, path) already present is left as it is
/// and not counted — `catalog rebuild` may run twice over one tape. Returns
/// the rows written. Run it inside the caller's transaction.
///
/// Issue #413: the rows are gathered in a TEMP table first, then written by
/// one `INSERT … SELECT` into `paths` and one into `file_versions`. Row by
/// row, every statement opened a savepoint and FTS5 flushed its pending
/// index at each one, so every path became its own index segment plus
/// merges: 306 s for 184k rows on a fresh catalog. One statement flushes the
/// search index once. The same path twice in `entries` is refused by
/// `paths`' UNIQUE constraint, as it always was by `files`'.
pub fn insert_version(
    conn: &Connection,
    snapshot_id: i64,
    entries: impl IntoIterator<Item = Result<FileEntry>>,
) -> Result<usize> {
    let unit_id = unit_of(conn, snapshot_id)?;
    gathered(conn, entries, || {
        conn.execute(
            "INSERT INTO paths (unit_id, path)
             SELECT ?1, t.path FROM temp.version_files_in t
              WHERE NOT EXISTS (SELECT 1 FROM paths p WHERE p.unit_id = ?1 AND p.path = t.path)
              ORDER BY t.seq",
            params![unit_id],
        )?;
        Ok(conn.execute(
            "INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes, mtime_ns,
                                        sha256, link_target)
             SELECT ?1, p.id, t.kind, t.size_bytes, t.mtime_ns, t.sha256, t.link_target
               FROM temp.version_files_in t
               JOIN paths p ON p.unit_id = ?2 AND p.path = t.path
              WHERE NOT EXISTS (SELECT 1 FROM file_versions fv
                                 WHERE fv.snapshot_id = ?1 AND fv.path_id = p.id)
              ORDER BY t.seq",
            params![snapshot_id, unit_id],
        )?)
    })
}

/// Run `f` over `entries` gathered in the TEMP table `version_files_in`
/// (`seq` is the order they came in), which is emptied before and after.
fn gathered<R>(
    conn: &Connection,
    entries: impl IntoIterator<Item = Result<FileEntry>>,
    f: impl FnOnce() -> Result<R>,
) -> Result<R> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS version_files_in (
             seq         INTEGER PRIMARY KEY,
             path        TEXT NOT NULL,
             kind        INTEGER NOT NULL,
             size_bytes  INTEGER NOT NULL,
             mtime_ns    INTEGER,
             sha256      BLOB,
             link_target TEXT
         );
         DELETE FROM temp.version_files_in;",
    )?;
    let written = (|| -> Result<R> {
        {
            let mut gather = conn.prepare(
                "INSERT INTO temp.version_files_in
                     (path, kind, size_bytes, mtime_ns, sha256, link_target)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for entry in entries {
                let e = entry?;
                gather.execute(params![
                    e.path,
                    e.kind,
                    e.size_bytes,
                    e.mtime_ns,
                    e.sha256.as_ref().map(|h| h.as_slice()),
                    e.link_target,
                ])?;
            }
        }
        f()
    })();
    // Emptied on every outcome: the TEMP table lives as long as the
    // connection, and a failed batch must not leak into the next one.
    // The batch's own error, if any, is the one reported.
    let cleared = conn.execute("DELETE FROM temp.version_files_in", []);
    let written = written?;
    cleared?;
    Ok(written)
}

/// What [`compare_version`] counted, of the paths a tape lists for a version
/// against the catalog's rows of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListComparison {
    /// Rows in the tape's list, and in the catalog's.
    pub tape_rows: i64,
    pub catalog_rows: i64,
    /// Paths of the tape's list the catalog's version does not hold.
    pub only_on_tape: i64,
    /// Rows of the catalog's version the tape's list does not name:
    /// `catalog_rows` less the tape's rows that matched one (review of r33,
    /// S2). 0 when the catalog has no row of the version.
    pub only_in_catalog: i64,
    /// Paths both hold with another kind or link target, or, for a regular
    /// file, another size or another sha256 where both record one.
    pub changed: i64,
    /// Regular files both hold where a side records no sha256.
    pub unhashed: i64,
    /// Paths both hold, directories aside, with another mtime
    /// ([`mtime_agrees`]).
    pub mtime_moved: i64,
    /// The catalog's size of the unit's dotfile less the tape's.
    pub dotfile_delta: i64,
    /// The first ten paths counted in `only_on_tape` or `changed`.
    pub examples: Vec<String>,
}

/// Compare `entries`, a tape's list of the version `snapshot_id` is in the
/// catalog, with the catalog's rows, writing nothing (r33, the CTO's ruling
/// of 2026-12-22). The unit's own dotfile is compared by kind only, as
/// `stage create` compares it (#562): tapectl rewrites it. A path the
/// catalog holds and the tape does not is counted, not named
/// (`only_in_catalog`).
pub fn compare_version(
    conn: &Connection,
    snapshot_id: i64,
    entries: impl IntoIterator<Item = Result<FileEntry>>,
) -> Result<ListComparison> {
    // `fv.kind IS NULL` is a path the catalog's version lacks.
    const CHANGED: &str = "(t.kind <> fv.kind OR t.link_target IS NOT fv.link_target
          OR (t.kind = 1 AND t.path <> ?3
              AND (t.size_bytes <> fv.size_bytes
                   OR (t.sha256 IS NOT NULL AND fv.sha256 IS NOT NULL AND t.sha256 <> fv.sha256))))";
    const BOTH: &str = "temp.version_files_in t
          LEFT JOIN paths p ON p.unit_id = ?2 AND p.path = t.path
          LEFT JOIN file_versions fv ON fv.snapshot_id = ?1 AND fv.path_id = p.id";
    let unit_id = unit_of(conn, snapshot_id)?;
    let dotfile = crate::unit::dotfile::UNIT_DOTFILE;
    let bound = params![snapshot_id, unit_id, dotfile];
    gathered(conn, entries, || {
        let mut found = conn.query_row(
            &format!(
                "SELECT COUNT(*),
                        (SELECT COUNT(*) FROM file_versions WHERE snapshot_id = ?1),
                        COALESCE(SUM(fv.kind IS NULL), 0),
                        COALESCE(SUM(fv.kind IS NOT NULL AND {CHANGED}), 0),
                        COALESCE(SUM(t.kind = 1 AND fv.kind = 1 AND t.path <> ?3
                                     AND (t.sha256 IS NULL OR fv.sha256 IS NULL)), 0),
                        COALESCE(SUM(fv.kind IS NOT NULL AND t.kind <> 0 AND t.path <> ?3
                                     AND NOT {agrees}), 0),
                        COALESCE(SUM(CASE WHEN t.path = ?3 AND fv.kind IS NOT NULL
                                          THEN fv.size_bytes - t.size_bytes ELSE 0 END), 0)
                   FROM {BOTH}",
                agrees = mtime_agrees_sql("t.mtime_ns", "fv.mtime_ns"),
            ),
            bound,
            |r| {
                Ok(ListComparison {
                    tape_rows: r.get(0)?,
                    catalog_rows: r.get(1)?,
                    only_on_tape: r.get(2)?,
                    only_in_catalog: 0,
                    changed: r.get(3)?,
                    unhashed: r.get(4)?,
                    mtime_moved: r.get(5)?,
                    dotfile_delta: r.get(6)?,
                    examples: Vec::new(),
                })
            },
        )?;
        found.only_in_catalog = found.catalog_rows - (found.tape_rows - found.only_on_tape);
        if found.only_on_tape + found.changed > 0 {
            found.examples = conn
                .prepare(&format!(
                    "SELECT t.path FROM {BOTH} WHERE fv.kind IS NULL OR {CHANGED}
                      ORDER BY t.seq LIMIT 10"
                ))?
                .query_map(bound, |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(found)
    })
}

/// Fill in the sha256 of every file of a staging's version that has none
/// (the first staging establishes the baseline; issue #32/H6), from the
/// staging's file table, in one statement (2.1.1: one UPDATE per hashed
/// member had made `stage create` two statements per file, #416 item 11's
/// budget is one).
///
/// - Only a `file_versions` row of the staging's own version
///   (`stage_sets.snapshot_id`) whose `sha256 IS NULL` is set: a baseline
///   already recorded is never overwritten, whatever the stream says.
/// - The source is every `stage_files` row of the staging that carries a
///   hash (`f` and `h`), matched by `path_id`: both tables intern their paths
///   under the version's unit, so a path is the same id in each.
/// - A path the stream holds twice takes the hash of its FIRST hashed row
///   (the lowest `seq`), as the per-row loop did, whose `sha256 IS NULL`
///   guard let the first write win.
///
/// Indexed throughout (pinned by `backfill_checksums_searches_the_indexes`):
/// the staging's rows by their primary key, each one's first hashed row by
/// `idx_stage_files_path` (named, so that no planner statistics turn the
/// search into a walk of the whole staging per row), and its version row
/// by `file_versions`' primary key.
pub const BACKFILL_FROM_FILE_TABLE_SQL: &str = "UPDATE file_versions SET sha256 = f.sha256
       FROM stage_files f
      WHERE f.stage_set_id = ?1
        AND f.sha256 IS NOT NULL
        AND f.seq = (SELECT MIN(g.seq) FROM stage_files g INDEXED BY idx_stage_files_path
                      WHERE g.stage_set_id = ?1 AND g.path_id = f.path_id
                        AND g.sha256 IS NOT NULL)
        AND file_versions.snapshot_id = (SELECT snapshot_id FROM stage_sets WHERE id = ?1)
        AND file_versions.path_id = f.path_id
        AND file_versions.sha256 IS NULL";

/// [`BACKFILL_FROM_FILE_TABLE_SQL`] for `stage_set_id`, whose file table
/// must already be written (`db::stage_files::insert`). Returns the rows
/// whose baseline it established.
pub fn backfill_sha256_from_file_table(conn: &Connection, stage_set_id: i64) -> Result<usize> {
    Ok(conn.execute(BACKFILL_FROM_FILE_TABLE_SQL, params![stage_set_id])?)
}

/// Remove `snapshot_id`'s file list. Its paths stay interned: a path row is
/// the unit's, and outlives any one version. Returns the rows removed.
pub fn delete_version(conn: &Connection, snapshot_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM file_versions WHERE snapshot_id = ?1",
        params![snapshot_id],
    )?)
}

/// Test fixtures and assertions over a version's file list, in the old
/// `files` vocabulary (a `file_type` name, a hex sha256), keyed by
/// `(snapshot_id, path)`. Public so the integration tests can use them too;
/// production code goes through the functions above. Every helper panics on
/// a database error: these are for tests only.
#[doc(hidden)]
pub mod fixture {
    use super::*;

    /// Add one row to `snapshot_id`'s file list.
    pub fn insert(
        conn: &Connection,
        snapshot_id: i64,
        path: &str,
        size_bytes: i64,
        file_type: &str,
        sha256: Option<&str>,
    ) {
        insert_entry(
            conn,
            snapshot_id,
            FileEntry {
                path: path.to_string(),
                kind: FileKind::from_name(file_type)
                    .unwrap_or_else(|| panic!("unknown file_type {file_type:?}")),
                size_bytes,
                mtime_ns: None,
                sha256: sha256.map(|h| sha256_from_hex(h).expect("a 64-hex fixture sha256")),
                link_target: None,
            },
        );
    }

    pub fn insert_entry(conn: &Connection, snapshot_id: i64, entry: FileEntry) {
        insert_version(conn, snapshot_id, [Ok(entry)]).expect("fixture file row");
    }

    /// The rows `snapshot_id` holds, or only the one for `path`.
    pub fn count(conn: &Connection, snapshot_id: i64, path: Option<&str>) -> i64 {
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM {VERSION_FILES}
                 WHERE fv.snapshot_id = ?1 AND (?2 IS NULL OR p.path = ?2)"
            ),
            params![snapshot_id, path],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// `path`'s sha256 in `snapshot_id`, as hex. Panics if there is no row.
    pub fn sha256(conn: &Connection, snapshot_id: i64, path: &str) -> Option<String> {
        conn.query_row(
            &format!(
                "SELECT fv.sha256 FROM {VERSION_FILES}
                 WHERE fv.snapshot_id = ?1 AND p.path = ?2"
            ),
            params![snapshot_id, path],
            |r| r.get::<_, Option<Vec<u8>>>(0),
        )
        .map(sha256_column)
        .unwrap()
    }

    /// `path`'s recorded size in `snapshot_id`. Panics if there is no row.
    pub fn size(conn: &Connection, snapshot_id: i64, path: &str) -> i64 {
        conn.query_row(
            &format!(
                "SELECT fv.size_bytes FROM {VERSION_FILES}
                 WHERE fv.snapshot_id = ?1 AND p.path = ?2"
            ),
            params![snapshot_id, path],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Overwrite (or clear) `path`'s sha256 in `snapshot_id`, whatever it was.
    pub fn set_sha256(conn: &Connection, snapshot_id: i64, path: &str, hex: Option<&str>) {
        let hash = hex.map(|h| sha256_from_hex(h).expect("a 64-hex fixture sha256"));
        let n = conn
            .execute(
                "UPDATE file_versions SET sha256 = ?1
                 WHERE snapshot_id = ?2
                   AND path_id = (SELECT id FROM paths
                                   WHERE unit_id = (SELECT unit_id FROM snapshots WHERE id = ?2)
                                     AND path = ?3)",
                params![hash.as_ref().map(|h| h.as_slice()), snapshot_id, path],
            )
            .unwrap();
        assert_eq!(n, 1, "no row for {path:?} in snapshot {snapshot_id}");
    }

    /// Remove `path` from `snapshot_id`'s file list.
    pub fn delete(conn: &Connection, snapshot_id: i64, path: &str) {
        let n = conn
            .execute(
                "DELETE FROM file_versions
                 WHERE snapshot_id = ?1
                   AND path_id = (SELECT id FROM paths
                                   WHERE unit_id = (SELECT unit_id FROM snapshots WHERE id = ?1)
                                     AND path = ?2)",
                params![snapshot_id, path],
            )
            .unwrap();
        assert_eq!(n, 1, "no row for {path:?} in snapshot {snapshot_id}");
    }

    /// `snapshot_id`'s non-directory `(path, size)` rows, by path.
    pub fn non_dirs(conn: &Connection, snapshot_id: i64) -> Vec<(String, i64)> {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT p.path, fv.size_bytes FROM {VERSION_FILES}
                 WHERE fv.snapshot_id = ?1 AND fv.kind <> 0 ORDER BY p.path"
            ))
            .unwrap();
        stmt.query_map(params![snapshot_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_codes_are_the_columns_check() {
        let conn = crate::db::open_memory().unwrap();
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'file_versions'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("CHECK(kind IN (0, 1, 2, 3))"), "{sql}");
        for kind in [
            FileKind::Dir,
            FileKind::Regular,
            FileKind::Symlink,
            FileKind::Special,
        ] {
            assert_eq!(FileKind::from_code(kind.code()), Some(kind));
        }
        assert_eq!(FileKind::from_code(4), None);
    }

    #[test]
    fn sha256_hex_round_trips_and_refuses_what_would_not() {
        let hex = "00ff10a0".repeat(8);
        let bytes = sha256_from_hex(&hex).unwrap();
        assert_eq!(bytes[1], 0xff);
        assert_eq!(sha256_to_hex(&bytes), hex);
        for bad in [
            "",
            "deadbeef",
            &"AB".repeat(32),
            &"g0".repeat(32),
            &"a".repeat(65),
        ] {
            assert!(sha256_from_hex(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn mtime_text_round_trips_only_in_the_walks_spelling() {
        let ns = mtime_ns_from_rfc3339("2026-09-01T12:00:00+00:00")
            .unwrap()
            .unwrap();
        assert_eq!(ns, 1_788_264_000 * 1_000_000_000);
        assert_eq!(
            mtime_ns_to_rfc3339(ns).as_deref(),
            Some("2026-09-01T12:00:00+00:00")
        );
        assert_eq!(mtime_ns_from_secs(1_788_264_000), Some(ns));
        // What the walk itself produces, compared as the stored value.
        let walked = chrono::DateTime::from_timestamp(1_788_264_000, 0)
            .unwrap()
            .to_rfc3339();
        assert_eq!(mtime_ns_from_rfc3339(&walked).unwrap(), Some(ns));
        // The walk's spelling, past what an i64 of nanoseconds holds: no
        // mtime, as a fresh walk of such a file records.
        for far in ["2300-01-01T00:00:00+00:00", "1600-01-01T00:00:00+00:00"] {
            assert_eq!(mtime_ns_from_rfc3339(far).unwrap(), None, "{far}");
        }
        assert_eq!(mtime_ns_from_secs(10_000_000_000), None);
        // 1601-01-01, a zero NTFS time: no mtime, as for any far-off file.
        assert_eq!(mtime_ns_from_secs(-11_644_473_600), None);
        for bad in [
            "2026-09-01T12:00:00Z",
            "2026-09-01T14:00:00+02:00",
            "2026-09-01",
            "",
        ] {
            assert!(
                mtime_ns_from_rfc3339(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert_eq!(
            mtime_ns_to_rfc3339(-1_000_000_000).as_deref(),
            Some("1969-12-31T23:59:59+00:00")
        );
    }

    /// Issue #413: a version's file list reaches the search index in ONE
    /// flush. Written row by row, every statement opened a savepoint and
    /// FTS5 flushed its pending index on each, so every path became its own
    /// segment plus merges: superlinear, 306 s for 184k rows on a fresh
    /// catalog. Counted, not timed: the writes to `paths_fts_data` (the
    /// index's segments), on a catalog `db::open` created, which is the
    /// shape (and the `PRAGMA optimize` statistics) a DR rebuild meets.
    #[test]
    fn a_version_reaches_the_search_index_in_one_flush() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        const N: usize = 3_000;
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("tapectl.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name, is_operator, status) VALUES (1, 't', 1, 'active');
             INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u', 'u', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path) VALUES (1, 1, 1, '/s');",
        )
        .unwrap();

        let writes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&writes);
        conn.update_hook(Some(
            move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                if table == "paths_fts_data" {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            },
        ))
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let written = insert_version(
            &tx,
            1,
            (0..N).map(|i| {
                Ok(FileEntry {
                    path: format!("album{}/photo_{i:05}.jpg", i % 7),
                    kind: FileKind::Regular,
                    size_bytes: i as i64,
                    mtime_ns: Some(i as i64),
                    sha256: None,
                    link_target: None,
                })
            }),
        )
        .unwrap();
        tx.commit().unwrap();
        conn.update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>)
            .unwrap();

        assert_eq!(written, N, "positive control: every row written");
        let indexed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM paths_fts WHERE paths_fts MATCH 'photo*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            indexed, N as i64,
            "positive control: every path is searchable"
        );
        let n = writes.load(Ordering::SeqCst);
        assert!(n > 0, "positive control: the hook sees the index's writes");
        assert!(
            n < N / 20,
            "{n} writes to the search index for {N} paths: it must be flushed once, \
             not once per row"
        );
    }

    /// A row 2.4.0 recorded in whole seconds agrees with the same file read
    /// to the nanosecond, on either side, before 1970 too; two times with a
    /// fraction agree only when equal. The SQL says the same of each pair.
    #[test]
    fn a_whole_second_row_agrees_with_any_time_in_its_second() {
        const S: i64 = 1_788_264_000 * SECOND;
        let cases = [
            (Some(S), Some(S), true),
            (Some(S), Some(S + 1), true),
            (Some(S), Some(S + SECOND - 1), true),
            (Some(S), Some(S + SECOND), false),
            (Some(S), Some(S - 1), false),
            (Some(S + 1), Some(S + 2), false),
            (Some(S + 1), Some(S + 1), true),
            (Some(-SECOND), Some(-SECOND + 5), true),
            (Some(-SECOND), Some(-SECOND - 5), false),
            (Some(0), Some(-1), false),
            (Some(i64::MAX), Some(i64::MIN), false),
            (Some(S), None, false),
            (None, None, true),
        ];
        let conn = Connection::open_in_memory().unwrap();
        let sql = format!("SELECT {}", mtime_agrees_sql("?1", "?2"));
        for (a, b, expected) in cases {
            for (a, b) in [(a, b), (b, a)] {
                assert_eq!(mtime_agrees(a, b), expected, "{a:?} {b:?}");
                let said: bool = conn.query_row(&sql, params![a, b], |r| r.get(0)).unwrap();
                assert_eq!(said, expected, "SQL: {a:?} {b:?}");
            }
        }
    }

    /// `catalog rebuild`'s comparison of a tape's list with the catalog's
    /// version: whole seconds on one side are no other mtime, a fraction
    /// that differs is.
    #[test]
    fn a_tapes_whole_seconds_are_not_a_moved_mtime() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name) VALUES (1, 't');
             INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u', 'photos', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path) VALUES (1, 1, 1, '/p');",
        )
        .unwrap();
        let entry = |path: &str, mtime_ns: i64| {
            Ok(FileEntry {
                path: path.into(),
                kind: FileKind::Regular,
                size_bytes: 1,
                mtime_ns: Some(mtime_ns),
                sha256: None,
                link_target: None,
            })
        };
        insert_version(
            &conn,
            1,
            [entry("a", 5 * SECOND + 7), entry("b", 5 * SECOND + 7)],
        )
        .unwrap();
        let found = compare_version(
            &conn,
            1,
            [entry("a", 5 * SECOND), entry("b", 5 * SECOND + 8)],
        )
        .unwrap();
        assert_eq!((found.mtime_moved, found.changed), (1, 0), "{found:?}");
    }
}
