//! Whether the file search index (`paths_fts`, FTS5 over `paths`) holds what
//! `paths` does, and its rebuild. `db fsck` asks and repairs it here.
//!
//! The index is external content: the paths themselves are in `paths`, which
//! triggers keep it in step with, so an index that is wrong or empty loses
//! nothing and only makes `catalog search` miss files. SQLite's own
//! `PRAGMA integrity_check` compares the index with itself, never with
//! `paths`: an emptied index is `ok` to it.

use rusqlite::{params, Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::error::Result;

/// The rows `paths` holds and the rows the index knows of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub paths: i64,
    pub indexed: i64,
}

/// What [`check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Agrees,
    Differs(Counts),
    /// The counts agree, and FTS5's own comparison was not run: it needs the
    /// write lock, which another command holds now.
    CountsAgreeOnly,
}

/// What `PRAGMA integrity_check` said of a catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    Ok,
    /// Only this index is damaged: the catalog's own tables are whole, and
    /// the index is made again from them. No reason to call the catalog
    /// damaged, nor to put an older one in its place.
    OnlyTheIndex,
    Damaged,
}

/// Read `PRAGMA integrity_check`'s lines (one `ok` for a sound database).
/// SQLite's words for a damaged index are "malformed inverted index for FTS5
/// table main.paths_fts" and "fts5: corruption found reading blob … from
/// table "paths_fts""; one it could not validate for another reason (an
/// input error) is not known to be mended by a rebuild.
pub fn integrity(lines: &[String]) -> Integrity {
    if lines.len() == 1 && lines[0] == "ok" {
        return Integrity::Ok;
    }
    let of_the_index = |line: &String| {
        line.contains("paths_fts")
            && (line.contains("malformed inverted index for FTS5 table")
                || line.starts_with("fts5: corruption found"))
    };
    match !lines.is_empty() && lines.iter().all(of_the_index) {
        true => Integrity::OnlyTheIndex,
        false => Integrity::Damaged,
    }
}

/// The two counts, read alone: no lock, nothing written.
pub fn counts(conn: &Connection) -> Result<Counts> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM paths), (SELECT COUNT(*) FROM paths_fts_docsize)",
        [],
        |r| {
            Ok(Counts {
                paths: r.get(0)?,
                indexed: r.get(1)?,
            })
        },
    )?)
}

/// Compare the index with `paths`: the counts always, and each word of each
/// path by FTS5's own check when the write lock is free at once (the check
/// is an INSERT to SQLite, though it writes nothing; about a second for
/// 200,000 paths).
pub fn check(conn: &Connection) -> Result<Answer> {
    let counts = counts(conn)?;
    if counts.paths != counts.indexed {
        return Ok(Answer::Differs(counts));
    }
    let Some(tx) = write_lock_if_free(conn)? else {
        return Ok(Answer::CountsAgreeOnly);
    };
    let asked = tx.execute(
        "INSERT INTO paths_fts(paths_fts, rank) VALUES('integrity-check', 1)",
        [],
    );
    tx.rollback()?;
    match asked {
        Ok(_) => Ok(Answer::Agrees),
        // FTS5's way of saying that the two differ, which reads "database
        // disk image is malformed" and is not true of the catalog.
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseCorrupt) => {
            Ok(Answer::Differs(counts))
        }
        Err(e) => Err(e.into()),
    }
}

/// An IMMEDIATE transaction, or `None` when another connection holds the
/// write lock: asked once, without `busy_timeout`'s wait.
fn write_lock_if_free(conn: &Connection) -> Result<Option<Transaction<'_>>> {
    let wait: u32 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let begun = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    conn.busy_timeout(std::time::Duration::from_millis(wait.into()))?;
    match begun {
        Ok(tx) => Ok(Some(tx)),
        Err(e) if super::busy::is_busy(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The finding for an index that differs.
pub fn finding(counts: Counts) -> String {
    format!(
        "the file search index does not match the catalog's paths ({}, {} indexed): searches \
         miss files. `tapectl db fsck --repair` rebuilds it; nothing is lost",
        crate::render::plural(counts.paths, "path", "paths"),
        counts.indexed
    )
}

/// Make the index again from `paths`, inside the caller's transaction.
/// Nothing is lost: it holds nothing `paths` does not.
pub fn rebuild(tx: &Connection) -> Result<()> {
    tx.execute(
        "INSERT INTO paths_fts(paths_fts) VALUES(?1)",
        params!["rebuild"],
    )?;
    Ok(())
}
