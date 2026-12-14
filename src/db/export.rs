//! Streaming JSON export of the live database (issue #61).
//!
//! `db export` must emit one complete JSON document to stdout: the schema
//! version (`PRAGMA user_version`), plus every user table (enumerated at
//! runtime from `sqlite_master`, never hardcoded) as an array of row
//! objects keyed by column name. Tables can hold millions of rows (`file_versions`,
//! `paths`), so this writes incrementally to a `BufWriter` around
//! a locked stdout handle instead of building a `serde_json::Value` (or a
//! `String`) of the whole database in memory — peak memory tracks one row,
//! not one table or the whole dump. Every table is read inside one read
//! transaction, so the dump is one snapshot of the catalog, whatever a
//! writer commits while it streams (WAL: the reader never blocks it).
//!
//! Nothing may be written to stdout on this path except the JSON document
//! itself (issue #56's defect class): no progress lines, no summary. Use
//! `tracing::warn!` (stderr) if something needs saying.

use std::io::Write;

use rusqlite::types::ValueRef;
use rusqlite::Connection;

use crate::error::Result;

/// Escape and write a JSON string literal (including the surrounding
/// quotes) for `s` to `out`.
fn write_json_string<W: Write>(out: &mut W, s: &str) -> std::io::Result<()> {
    out.write_all(b"\"")?;
    for c in s.chars() {
        match c {
            '"' => out.write_all(b"\\\"")?,
            '\\' => out.write_all(b"\\\\")?,
            '\n' => out.write_all(b"\\n")?,
            '\r' => out.write_all(b"\\r")?,
            '\t' => out.write_all(b"\\t")?,
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32)?;
            }
            c => {
                let mut buf = [0u8; 4];
                out.write_all(c.encode_utf8(&mut buf).as_bytes())?;
            }
        }
    }
    out.write_all(b"\"")
}

/// Render a single SQLite column value as a JSON value string, writing it
/// to `out`.
///
/// Type mapping: INTEGER -> JSON number, REAL -> JSON number, TEXT -> JSON
/// string, NULL -> `null`, BLOB -> a lowercase hex string (documented here
/// since JSON has no native binary type).
pub fn write_json_value<W: Write>(out: &mut W, value: ValueRef<'_>) -> std::io::Result<()> {
    match value {
        ValueRef::Null => out.write_all(b"null"),
        ValueRef::Integer(i) => write!(out, "{i}"),
        ValueRef::Real(f) => {
            if f.is_finite() {
                write!(out, "{f}")
            } else {
                // JSON has no NaN/Infinity; fall back to null rather than
                // emitting an invalid document.
                out.write_all(b"null")
            }
        }
        ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t);
            write_json_string(out, &s)
        }
        ValueRef::Blob(b) => {
            let mut hex = String::with_capacity(b.len() * 2);
            for byte in b {
                hex.push_str(&format!("{byte:02x}"));
            }
            write_json_string(out, &hex)
        }
    }
}

/// The tables worth exporting: every real user table, minus SQLite's own
/// `sqlite_%` internals, minus FTS5 virtual tables and their shadows.
///
/// Enumerated at runtime rather than hardcoded — a fixed list silently
/// stops exporting whatever the next migration adds, which is the drift
/// that made the old seven-table count block wrong in the first place.
///
/// **Why FTS is excluded.** `paths_fts` is a `CREATE VIRTUAL TABLE ... fts5`
/// index over `paths`, and SQLite materializes it as four shadow tables
/// (`_data`, `_idx`, `_docsize`, `_config`). Those hold the serialized
/// inverted index as opaque BLOBs — hex-encoding them would bloat the dump
/// enormously with bytes that mean nothing outside SQLite's FTS
/// implementation, and they cannot be restored by inserting rows anyway:
/// FTS rebuilds them from `paths`, which IS exported. Dumping derived
/// binary state alongside its own source is worse than useless — it invites
/// an importer to try replaying it.
///
/// The exclusion is derived, not a name blocklist: any `CREATE VIRTUAL
/// TABLE` is skipped along with anything prefixed `<vtab>_`, so a future
/// virtual table is handled without editing this function.
fn exportable_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut vtab_stmt = conn.prepare(
        "SELECT name FROM sqlite_master \
         WHERE type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'",
    )?;
    let virtual_tables: Vec<String> = vtab_stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(vtab_stmt);

    let mut table_stmt = conn.prepare(
        "SELECT name FROM sqlite_master \
         WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let all: Vec<String> = table_stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(table_stmt);

    Ok(all
        .into_iter()
        .filter(|t| {
            !virtual_tables
                .iter()
                .any(|v| t == v || t.starts_with(&format!("{v}_")))
        })
        .collect())
}

/// Stream a full JSON dump of the database to `out`.
///
/// Enumerates tables from `sqlite_master` at runtime (never a hardcoded
/// list) and streams each table's rows one at a time so peak memory tracks
/// a single row.
///
/// **`schema_version` is `PRAGMA user_version`**, the level
/// `rusqlite_migration` records. (A 1.x catalog also carried a relic row
/// `meta.schema_version` that was never moved; the 2.x baseline writes
/// none, and this never read it.)
///
/// FTS5 virtual tables and their shadow tables are excluded — see
/// [`exportable_tables`].
///
/// **One snapshot.** Each statement outside a transaction reads its own
/// snapshot, so a writer committing between two tables would give a dump
/// of a state the catalog was never in (T10). The whole export runs in one
/// read transaction, opened here unless the caller already holds one, and
/// ended without a write.
pub fn export_json<W: Write>(conn: &Connection, out: &mut W) -> Result<()> {
    let snapshot = if conn.is_autocommit() {
        Some(conn.unchecked_transaction()?)
    } else {
        None
    };
    stream_json(conn, out)?;
    if let Some(tx) = snapshot {
        tx.commit()?;
    }
    Ok(())
}

/// [`export_json`]'s body, inside its read transaction.
fn stream_json<W: Write>(conn: &Connection, out: &mut W) -> Result<()> {
    let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;

    out.write_all(b"{\"schema_version\":")?;
    out.write_all(schema_version.to_string().as_bytes())?;
    out.write_all(b",\"tables\":{")?;

    let table_names = exportable_tables(conn)?;

    for (ti, table) in table_names.iter().enumerate() {
        if ti > 0 {
            out.write_all(b",")?;
        }
        write_json_string(out, table)?;
        out.write_all(b":[")?;

        // Table names come from sqlite_master, not user input, so this is
        // not string-interpolated SQL injection — same pattern the old
        // hardcoded-list export used.
        let mut row_stmt = conn.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let col_count = row_stmt.column_count();
        let col_names: Vec<String> = (0..col_count)
            .map(|i| row_stmt.column_name(i).unwrap_or("").to_string())
            .collect();

        let mut rows = row_stmt.query([])?;
        let mut ri = 0usize;
        while let Some(row) = rows.next()? {
            if ri > 0 {
                out.write_all(b",")?;
            }
            out.write_all(b"{")?;
            for (ci, col_name) in col_names.iter().enumerate() {
                if ci > 0 {
                    out.write_all(b",")?;
                }
                write_json_string(out, col_name)?;
                out.write_all(b":")?;
                let value = row.get_ref(ci)?;
                write_json_value(out, value)?;
            }
            out.write_all(b"}")?;
            ri += 1;
        }

        out.write_all(b"]")?;
    }

    out.write_all(b"}}")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(value: ValueRef<'_>) -> String {
        let mut buf = Vec::new();
        write_json_value(&mut buf, value).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn integer_maps_to_number() {
        assert_eq!(render(ValueRef::Integer(42)), "42");
        assert_eq!(render(ValueRef::Integer(-7)), "-7");
    }

    #[test]
    fn real_maps_to_number() {
        assert_eq!(render(ValueRef::Real(3.5)), "3.5");
    }

    #[test]
    fn text_maps_to_string() {
        assert_eq!(render(ValueRef::Text(b"hello")), "\"hello\"");
    }

    #[test]
    fn text_with_special_chars_is_escaped() {
        assert_eq!(render(ValueRef::Text(b"a\"b\\c\nd")), "\"a\\\"b\\\\c\\nd\"");
    }

    #[test]
    fn null_maps_to_json_null() {
        assert_eq!(render(ValueRef::Null), "null");
    }

    #[test]
    fn blob_maps_to_hex_string() {
        assert_eq!(
            render(ValueRef::Blob(&[0xde, 0xad, 0xbe, 0xef])),
            "\"deadbeef\""
        );
    }

    #[test]
    fn blob_empty_maps_to_empty_hex_string() {
        assert_eq!(render(ValueRef::Blob(&[])), "\"\"");
    }

    /// T10 (review round 1, ADR-0012 item 347 Q14): the dump is one
    /// snapshot of the catalog. A writer that commits between two tables'
    /// reads — here the sink itself, through a second connection, as soon
    /// as the first table's array closes — is not in the dump: the table
    /// read after the commit shows the catalog as it was when the export
    /// began. WAL, as every catalog is.
    #[test]
    fn t10_the_dump_is_one_snapshot_whatever_commits_between_tables() {
        struct CommitOnFirstClose {
            out: Vec<u8>,
            other: Option<Connection>,
        }
        impl Write for CommitOnFirstClose {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.out.extend_from_slice(buf);
                if buf.contains(&b']') {
                    if let Some(other) = self.other.take() {
                        other
                            .execute("INSERT INTO b_later (id) VALUES (99)", [])
                            .unwrap();
                    }
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("catalog.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE a_first (id INTEGER PRIMARY KEY);
             CREATE TABLE b_later (id INTEGER PRIMARY KEY);
             INSERT INTO a_first (id) VALUES (1);
             INSERT INTO b_later (id) VALUES (1);",
        )
        .unwrap();
        let mut sink = CommitOnFirstClose {
            out: Vec::new(),
            other: Some(Connection::open(&path).unwrap()),
        };
        export_json(&conn, &mut sink).unwrap();
        assert!(
            sink.other.is_none(),
            "positive control: the writer committed"
        );
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM b_later", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "positive control: the commit landed");
        let parsed: serde_json::Value = serde_json::from_slice(&sink.out).unwrap();
        assert_eq!(
            parsed["tables"]["b_later"],
            serde_json::json!([{"id": 1}]),
            "the row committed mid-export is not in the dump"
        );
    }

    #[test]
    fn export_json_produces_parseable_document_with_runtime_enumerated_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 6;
             CREATE TABLE locations (id INTEGER PRIMARY KEY, name TEXT, blob_col BLOB, notes TEXT);
             INSERT INTO locations (id, name, blob_col, notes) VALUES (1, 'vault', X'ab', NULL);",
        )
        .unwrap();

        let mut buf = Vec::new();
        export_json(&conn, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["schema_version"], 6);
        let locations = &parsed["tables"]["locations"];
        assert_eq!(locations[0]["id"], 1);
        assert_eq!(locations[0]["name"], "vault");
        assert_eq!(locations[0]["blob_col"], "ab");
        assert!(locations[0]["notes"].is_null());
    }

    /// FTS5 virtual tables and their four shadow tables must not appear.
    /// `files_fts_data`/`_idx` hold the serialized inverted index as opaque
    /// BLOBs: hex-encoding them bloats the dump with bytes meaningless
    /// outside SQLite, and they cannot be restored by inserting rows —
    /// FTS rebuilds them from `files`, which IS exported.
    #[test]
    fn fts_virtual_and_shadow_tables_are_excluded_but_the_source_table_is_not() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             INSERT INTO files (id, path) VALUES (1, 'a/b.txt');
             CREATE VIRTUAL TABLE files_fts USING fts5(path);
             INSERT INTO files_fts (path) VALUES ('a/b.txt');",
        )
        .unwrap();

        let tables = exportable_tables(&conn).unwrap();
        assert!(
            tables.contains(&"files".to_string()),
            "the real source table must still be exported: {tables:?}"
        );
        for excluded in [
            "files_fts",
            "files_fts_data",
            "files_fts_idx",
            "files_fts_docsize",
            "files_fts_config",
        ] {
            assert!(
                !tables.contains(&excluded.to_string()),
                "{excluded} is FTS-internal and must not be exported: {tables:?}"
            );
        }
    }
}
