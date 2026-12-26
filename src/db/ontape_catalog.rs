//! The on-tape `catalog.db` (issue #83): schema, row types, the shape
//! check, and the write/read halves both sides use.
//!
//! # What this IS
//!
//! The format of the small, standalone SQLite file that rides inside the
//! OPERATOR envelope on every volume (`docs/design/volume-format-v3.md` §1.4
//! and Appendix A.4, #83). It has an
//! external contract: `RECOVERY.md`'s "Querying `catalog.db`" section
//! documents this schema to an operator armed with nothing but `sqlite3` and
//! a decrypted envelope, and `catalog rebuild` (#136, `src/volume/rebuild.rs`)
//! reads it back to reconstruct catalog rows from a sealed tape when the
//! database is gone. Both readers need the same shape kept in one place —
//! before this module, the writer (`SCHEMA` + copy loops) and the reader
//! (four hand-written SELECTs over a partial re-declaration of the same
//! schema) drifted independently, and adding a column meant editing both.
//!
//! # What this is NOT
//!
//! This is not the Heir Kit's full `tapectl.db` (ADR-0009). The kit ships
//! the complete database — including `locations` and `cartridges`, which the
//! sacred plaintext-isolation invariant forbids from ever riding on tape —
//! because an heir needs to find a cartridge, not just prove one exists. This
//! module's file is deliberately narrower: everything a rebuild needs at
//! staging time for *this volume's write only*, inside an age envelope
//! encrypted to operator + escrow, and never a tenant envelope.
//!
//! # One shape
//!
//! `docs/design/volume-format-v3.md` §1.4 and Appendix A.4 are the normative
//! statement (one generation, D7; ADR-0012 items 258(d), 294, 295). Its
//! tables are exactly those `catalog rebuild` reads, plus each staging's
//! file table and id map, and nothing else: `tenants` (unit ownership),
//! `units`, `snapshots`, `stage_sets` (the escrow receipt, the stream's
//! length, the compression, its level and the tar line), `stage_slices`
//! (`sha256_plain`, `continues`), the main catalog's narrow per-file shape
//! `paths` + `file_versions`, and `stage_files` + `stage_ids` (ADR-0012 items
//! 265, 276; #557, #564) as the catalog database holds them, for the
//! stagings this tape holds a slice of. So a rebuild restores both, and a
//! copy written after a rebuild carries both. A `catalog.db` of any other
//! shape is refused, naming what was found ([`check_shape`]): there is no
//! compatibility (ADR-0012 items 242 and 258(d)).
//!
//! # What 2.5.0 added
//!
//! Six columns and a table: when each version was taken, what its snapshot
//! left out (`snapshots.taken_at`, `snapshots.left_out_recorded`,
//! `snapshot_left_out`), and when, by which tapectl and with which tar
//! command each staging was made, and which keys were proved to open it
//! (`stage_sets.staged_at`, `tapectl_version`, `tar_command`,
//! `decrypt_proof`). **A tape states one only when its writer's catalog
//! recorded it**: never a default and never today's date. The tapes tapectl
//! 2.0.0 to 2.4.0 wrote have none of them, and they are sound tapes, so
//! [`check_shape`] never asks for them: a reader takes a column or table the
//! file lacks as "not recorded".
//!
//! The file is stamped as the catalog database is: SQLite's
//! `application_id` is [`crate::db::APPLICATION_ID`], and `user_version` is
//! copied from the source catalog (2 since 2.5.0, 1 before). Neither says which
//! shape a file has, so [`check_shape`] probes the tables and columns too.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params_from_iter, Connection};

use super::files::{FileEntry, FileKind};
use crate::error::{Result, TapectlError};

/// Table/column subset carried into the snapshot: enough to answer "what
/// units/snapshots/files landed on this volume" without needing the source
/// `tapectl.db` — see `RECOVERY.md`'s "Querying `catalog.db`" section for
/// the schema as documented to the operator, and `volume-format-v3.md`
/// Appendix A.4 for the normative one. It is the only shape this tapectl
/// reads.
///
/// `paths` carries no `UNIQUE(unit_id, path)` index, unlike the main
/// catalog's: nothing reads this file by name, a rebuild interns paths into
/// its own catalog's index, and the index would store every path twice.
/// `stage_files` and `stage_ids` are the baseline's (Appendix A.3), checks
/// included, so a value outside a column's allowed set never reaches a
/// reader; their references to `stage_sets` and `paths` are not declared,
/// as no other table's are here.
const SCHEMA: &str = "
CREATE TABLE tenants (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL
);
CREATE TABLE units (
    id          INTEGER PRIMARY KEY,
    uuid        TEXT NOT NULL,
    name        TEXT NOT NULL,
    tenant_id   INTEGER NOT NULL,
    status      TEXT
);
CREATE TABLE snapshots (
    id            INTEGER PRIMARY KEY,
    unit_id       INTEGER NOT NULL,
    version       INTEGER NOT NULL,
    snapshot_type TEXT,
    source_path   TEXT,
    total_size    INTEGER,
    file_count    INTEGER,
    -- When `snapshot create` took this version (UTC, YYYY-MM-DD HH:MM:SS,
    -- by the clock of the host that took it).
    -- NULL: the catalog that wrote this tape did not record it.
    taken_at      TEXT,
    -- 1: snapshot_left_out holds the whole list of what this version left
    -- out (no row: nothing was). 0: not recorded.
    left_out_recorded INTEGER NOT NULL DEFAULT 0 CHECK(left_out_recorded IN (0, 1))
);
CREATE TABLE snapshot_left_out (
    snapshot_id INTEGER NOT NULL,
    seq         INTEGER NOT NULL CHECK(seq >= 0),
    reason      TEXT NOT NULL CHECK(reason IN ('pattern','socket')),
    pattern     TEXT,
    path        TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK(kind IN ('file','folder')),
    files       INTEGER NOT NULL CHECK(files >= 0),
    bytes       INTEGER NOT NULL CHECK(bytes >= 0),
    CHECK((reason = 'pattern') = (pattern IS NOT NULL)),
    PRIMARY KEY (snapshot_id, seq)
) WITHOUT ROWID;
CREATE TABLE stage_sets (
    id                   INTEGER PRIMARY KEY,
    snapshot_id          INTEGER NOT NULL,
    slice_size           INTEGER,
    num_slices           INTEGER,
    stream_bytes         INTEGER,
    total_encrypted_size INTEGER,
    key_fingerprints     TEXT,
    compression          TEXT,
    compression_level    INTEGER,
    tar_version          TEXT,
    -- When the stream was read and cut (UTC). NULL: not recorded.
    staged_at            TEXT,
    -- The tapectl that ran tar, cut, packed and encrypted these slices (File
    -- 0 names the one that wrote the tape). NULL: not recorded.
    tapectl_version      TEXT,
    -- How tar was run. NULL: not recorded.
    tar_command          TEXT,
    -- A JSON array: every slice was decrypted and compared as it was staged,
    -- and the public keys whose key file opened them all. NULL: not recorded.
    decrypt_proof        TEXT
                         CHECK(decrypt_proof IS NULL
                               OR (json_valid(decrypt_proof)
                                   AND json_type(decrypt_proof) = 'array'))
);
CREATE TABLE stage_slices (
    id               INTEGER PRIMARY KEY,
    stage_set_id     INTEGER NOT NULL,
    slice_number     INTEGER NOT NULL,
    size_bytes       INTEGER,
    encrypted_bytes  INTEGER,
    sha256_plain     TEXT,
    sha256_encrypted TEXT,
    continues        INTEGER NOT NULL DEFAULT 0 CHECK(continues IN (0, 1))
);
CREATE TABLE paths (
    id      INTEGER PRIMARY KEY,
    unit_id INTEGER NOT NULL,
    path    TEXT NOT NULL
);
CREATE TABLE file_versions (
    snapshot_id INTEGER NOT NULL,
    path_id     INTEGER NOT NULL,
    kind        INTEGER NOT NULL CHECK(kind IN (0, 1, 2, 3)),
    size_bytes  INTEGER NOT NULL,
    mtime_ns    INTEGER,
    sha256      BLOB CHECK(sha256 IS NULL
                           OR (typeof(sha256) = 'blob' AND length(sha256) = 32)),
    link_target TEXT,
    PRIMARY KEY (snapshot_id, path_id)
) WITHOUT ROWID;
CREATE TABLE stage_files (
    stage_set_id INTEGER NOT NULL,
    seq          INTEGER NOT NULL CHECK(seq >= 0),
    kind         TEXT NOT NULL CHECK(kind IN ('f','d','l','h','p','c','b')),
    slice        INTEGER NOT NULL CHECK(slice >= 1),
    path_id      INTEGER NOT NULL,
    size         INTEGER NOT NULL CHECK(size >= 0),
    sha256       BLOB CHECK(sha256 IS NULL
                            OR (typeof(sha256) = 'blob' AND length(sha256) = 32)),
    start        INTEGER NOT NULL CHECK(start >= 0),
    \"end\"        INTEGER NOT NULL CHECK(\"end\" > start),
    link_path_id INTEGER,
    CHECK((kind = 'h') = (link_path_id IS NOT NULL)),
    CHECK((kind IN ('f','h')) = (sha256 IS NOT NULL)),
    PRIMARY KEY (stage_set_id, seq)
) WITHOUT ROWID;
CREATE TABLE stage_ids (
    stage_set_id INTEGER NOT NULL,
    kind         TEXT NOT NULL CHECK(kind IN ('u','g')),
    id           INTEGER NOT NULL CHECK(id >= 0 AND id <= 4294967295),
    name         TEXT CHECK(name IS NULL OR name <> ''),
    PRIMARY KEY (stage_set_id, kind, id)
) WITHOUT ROWID;
";

/// True when `table` has a column named `column`, probed via
/// `PRAGMA table_info` rather than trusting any version number.
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let has = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .any(|c| c == column);
    Ok(has)
}

fn has_table(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

/// The tables, and the columns of them that an older shape lacked, that
/// every `catalog.db` tapectl 2.0.0 and later writes carries.
///
/// **What 2.5.0 added is not here and must not be** (see the module doc):
/// the tapes written before it lack it, and a name added here would refuse
/// every one of them.
const REQUIRED: &[(&str, &[&str])] = &[
    ("tenants", &[]),
    ("units", &[]),
    ("snapshots", &[]),
    (
        "stage_sets",
        &[
            "key_fingerprints",
            "stream_bytes",
            "compression",
            "compression_level",
            "tar_version",
        ],
    ),
    ("stage_slices", &["sha256_plain", "continues"]),
    ("paths", &[]),
    ("file_versions", &[]),
    ("stage_files", &[]),
    ("stage_ids", &[]),
];

/// Refuse an open `catalog.db` that is not the shape this tapectl writes
/// ([`SCHEMA`], `volume-format-v3.md` §1.4, Appendix A.4), naming what was
/// found: another `application_id`, every table or column it lacks, and a
/// `files` table, the per-file table of the shapes tapectl 1.x wrote before
/// 1.1.0. No other shape is read (ADR-0012 item 258(d)); a reader does not
/// guess.
pub fn check_shape(conn: &Connection) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    let application_id: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if application_id != crate::db::APPLICATION_ID {
        missing.push(format!(
            "application_id {application_id:#x}, not tapectl's {:#x}",
            crate::db::APPLICATION_ID
        ));
    }
    for &(table, columns) in REQUIRED {
        if !has_table(conn, table)? {
            missing.push(format!("no `{table}` table"));
            continue;
        }
        for column in columns {
            if !has_column(conn, table, column)? {
                missing.push(format!("no `{table}.{column}` column"));
            }
        }
    }
    if has_table(conn, "files")? {
        missing.push(
            "a `files` table (the per-file table of a catalog.db tapectl wrote before 1.1.0)"
                .to_string(),
        );
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(TapectlError::Other(format!(
        "catalog.db is not the shape this tapectl writes (volume-format-v3.md §1.4): it has {}. \
         This tapectl reads no other shape",
        missing.join(", ")
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantRow {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitRow {
    pub id: i64,
    pub uuid: String,
    pub name: String,
    pub tenant_id: i64,
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    pub id: i64,
    pub unit_id: i64,
    pub version: i64,
    pub snapshot_type: Option<String>,
    pub source_path: String,
    pub total_size: Option<i64>,
    pub file_count: Option<i64>,
    /// When `snapshot create` took the version (UTC, the catalog's form);
    /// `None`: this tape does not say.
    pub taken_at: Option<String>,
    /// Whether [`left_out`] gives everything the version left out; false:
    /// this tape does not say.
    pub left_out_recorded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSetRow {
    pub id: i64,
    pub snapshot_id: i64,
    pub slice_size: Option<i64>,
    pub num_slices: Option<i64>,
    /// The tar stream's length, its tail included (D11).
    pub stream_bytes: Option<i64>,
    pub total_encrypted_size: Option<i64>,
    pub key_fingerprints: Option<String>,
    /// As staging recorded it: `none`, `gzip`, `xz` or `zstd`.
    pub compression: Option<String>,
    /// The level each slice was packed at; NULL for none.
    pub compression_level: Option<i64>,
    /// The writer's `tar --version` first line.
    pub tar_version: Option<String>,
    /// When the staging was made (UTC, the catalog's form); `None`, as for
    /// the three below: this tape does not say.
    pub staged_at: Option<String>,
    /// The tapectl that made the staging.
    pub tapectl_version: Option<String>,
    /// How tar was run for it.
    pub tar_command: Option<String>,
    /// The JSON array of the public keys proved to open every slice.
    pub decrypt_proof: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceRow {
    pub id: i64,
    pub stage_set_id: i64,
    pub slice_number: i64,
    pub size_bytes: i64,
    pub encrypted_bytes: i64,
    pub sha256_plain: Option<String>,
    pub sha256_encrypted: String,
    /// The slice continues a member begun in the slice before it (D22).
    pub continues: bool,
}

/// One entry of one on-tape version, in the catalog's own terms
/// ([`FileEntry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub snapshot_id: i64,
    pub entry: FileEntry,
}

/// Every table of a `catalog.db`, read back typed.
#[derive(Debug, Clone, PartialEq)]
pub struct OnTapeCatalog {
    pub tenants: Vec<TenantRow>,
    pub units: Vec<UnitRow>,
    pub snapshots: Vec<SnapshotRow>,
    pub stage_sets: Vec<StageSetRow>,
    pub slices: Vec<SliceRow>,
    pub files: Vec<FileRow>,
}

/// One version's rows (`?1`) with their paths, in `path_id` order: the
/// order the writing catalog first interned each path — walk order for a
/// unit's first version; in a later version, paths new to the unit follow
/// all earlier ones. A range of `file_versions`' primary key; the bounds
/// keep it one even if a planner chose otherwise.
const FILE_VERSIONS_OF_SNAPSHOT: &str =
    "SELECT fv.path_id, p.path, fv.kind, fv.size_bytes, fv.mtime_ns, fv.sha256, fv.link_target
     FROM file_versions fv JOIN paths p ON p.id = fv.path_id
     WHERE fv.snapshot_id = ?1 AND fv.path_id BETWEEN ?2 AND ?3
     ORDER BY fv.path_id";

const FILE_VERSIONS_SPANS: &str =
    "SELECT snapshot_id, MIN(path_id), MAX(path_id) FROM file_versions GROUP BY snapshot_id";

/// Where each version's file rows lie in an open `catalog.db`, so a reader
/// streams one version at a time (issue #413) instead of holding every row of
/// the tape in memory: the per-file rows are nearly all of the file. One pass
/// over `file_versions` builds it.
#[derive(Debug, Clone)]
pub struct FileSpans {
    /// snapshot id -> the lowest and highest `file_versions.path_id` its
    /// rows occupy. A version with no rows has no entry.
    spans: HashMap<i64, (i64, i64)>,
}

impl FileSpans {
    pub fn read(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare(FILE_VERSIONS_SPANS)?;
        let spans = stmt
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<std::result::Result<HashMap<_, _>, _>>()?;
        Ok(FileSpans { spans })
    }

    /// Whether `snapshot_id` has any file rows in this file.
    pub fn contains(&self, snapshot_id: i64) -> bool {
        self.spans.contains_key(&snapshot_id)
    }

    /// The versions with file rows, ascending.
    pub fn snapshot_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.spans.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Hand `f` one version's entries as the catalog's own [`FileEntry`], in
    /// `path_id` order: the order the writing catalog first interned each
    /// path (walk order for a unit's first version; in a later version, paths
    /// new to the unit follow all earlier ones). A version with no rows is an
    /// empty iterator.
    ///
    /// A value that would not come back as what the writer recorded is
    /// refused, naming the row: a reader does not guess. A `kind` outside 0–3,
    /// a `sha256` that is not 32 bytes, or a path the writer never makes
    /// (absolute, a `..` component, a `/` from `\x2f`, or not its escape;
    /// #606 C-2) is refused; everything else is the catalog's own value.
    pub fn stream<R>(
        &self,
        conn: &Connection,
        snapshot_id: i64,
        f: impl FnOnce(&mut dyn Iterator<Item = Result<FileEntry>>) -> Result<R>,
    ) -> Result<R> {
        let Some(&(first, last)) = self.spans.get(&snapshot_id) else {
            return f(&mut std::iter::empty());
        };
        let bounds = rusqlite::params![snapshot_id, first, last];
        let mut stmt = conn.prepare(FILE_VERSIONS_OF_SNAPSHOT)?;
        let rows = stmt.query_map(bounds, |r| {
            Ok(FileVersionRow {
                path_id: r.get(0)?,
                path: r.get(1)?,
                kind: r.get(2)?,
                size_bytes: r.get(3)?,
                mtime_ns: r.get(4)?,
                sha256: r.get(5)?,
                link_target: r.get(6)?,
            })
        })?;
        let mut entries = rows.map(|row| row?.into_entry(snapshot_id));
        f(&mut entries)
    }
}

/// A `file_versions` row with its path, as stored. `kind` and
/// `sha256` are read untyped so a bad value is refused naming the row, not
/// as a bare type error.
struct FileVersionRow {
    path_id: i64,
    path: String,
    kind: rusqlite::types::Value,
    size_bytes: i64,
    mtime_ns: Option<i64>,
    sha256: rusqlite::types::Value,
    link_target: Option<String>,
}

impl FileVersionRow {
    fn into_entry(self, snapshot_id: i64) -> Result<FileEntry> {
        use rusqlite::types::Value;
        let bad = |what: String| {
            TapectlError::Other(format!(
                "catalog.db file_versions row (snapshot {snapshot_id}, path_id {}, {:?}): {what}",
                self.path_id, self.path
            ))
        };
        let kind = match &self.kind {
            Value::Integer(code) => FileKind::from_code(*code),
            _ => None,
        }
        .ok_or_else(|| bad(format!("kind {:?} is not 0, 1, 2 or 3", self.kind)))?;
        // The path, not a symbolic link's target: a target may be absolute or
        // climb out by `..`, as the link on disk did.
        crate::volume::filetable::check_member_path(&self.path).map_err(bad)?;
        let sha256 = match &self.sha256 {
            Value::Null => None,
            Value::Blob(b) if b.len() == 32 => {
                let mut h = [0u8; 32];
                h.copy_from_slice(b);
                Some(h)
            }
            other => {
                return Err(bad(format!(
                    "sha256 is not 32 bytes: {}",
                    match other {
                        Value::Blob(b) => format!("a {}-byte blob", b.len()),
                        v => format!("{v:?}"),
                    }
                )))
            }
        };
        Ok(FileEntry {
            path: self.path,
            kind,
            size_bytes: self.size_bytes,
            mtime_ns: self.mtime_ns,
            sha256,
            link_target: self.link_target,
        })
    }
}

/// Read every table of the `catalog.db` at `path`, refusing any shape but
/// the one this tapectl writes ([`check_shape`]). Rows are returned in `id`
/// order, which is also insertion order for every table this module writes,
/// and files version by version in the order [`FileSpans::stream`] gives
/// them.
pub fn read(path: &Path) -> Result<OnTapeCatalog> {
    let (conn, mut cat) = read_all_but_files(path)?;
    let spans = FileSpans::read(&conn)?;
    for snapshot_id in spans.snapshot_ids() {
        spans.stream(&conn, snapshot_id, |entries| {
            for entry in entries {
                cat.files.push(FileRow {
                    snapshot_id,
                    entry: entry?,
                });
            }
            Ok(())
        })?;
    }
    Ok(cat)
}

/// [`read`] without the per-file rows (left empty), and the open connection,
/// for a reader that streams them itself through [`FileSpans`]: they are
/// nearly all of a `catalog.db` (issue #413).
pub fn read_all_but_files(path: &Path) -> Result<(Connection, OnTapeCatalog)> {
    let conn = Connection::open(path)?;
    check_shape(&conn)?;
    // A column 2.5.0 added, or NULL where the file is older.
    let or_null = |table: &str, column: &str| -> Result<String> {
        Ok(if has_column(&conn, table, column)? {
            column.to_string()
        } else {
            "NULL".to_string()
        })
    };

    let tenants = {
        let mut stmt = conn.prepare("SELECT id, name FROM tenants ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(TenantRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let units = {
        let mut stmt =
            conn.prepare("SELECT id, uuid, name, tenant_id, status FROM units ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(UnitRow {
                    id: r.get(0)?,
                    uuid: r.get(1)?,
                    name: r.get(2)?,
                    tenant_id: r.get(3)?,
                    status: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let snapshots = {
        // The flag speaks of the table: without the table it says nothing.
        let recorded = if has_table(&conn, "snapshot_left_out")? {
            or_null("snapshots", "left_out_recorded")?
        } else {
            "NULL".to_string()
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, unit_id, version, snapshot_type, source_path, total_size, file_count,
                    {}, {recorded}
             FROM snapshots ORDER BY id",
            or_null("snapshots", "taken_at")?,
        ))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SnapshotRow {
                    id: r.get(0)?,
                    unit_id: r.get(1)?,
                    version: r.get(2)?,
                    snapshot_type: r.get(3)?,
                    source_path: r.get(4)?,
                    total_size: r.get(5)?,
                    file_count: r.get(6)?,
                    taken_at: recorded_time(r, 7, "snapshots.taken_at")?,
                    left_out_recorded: match r.get::<_, Option<i64>>(8)? {
                        None | Some(0) => false,
                        Some(1) => true,
                        Some(other) => {
                            let (id, version): (i64, i64) = (r.get(0)?, r.get(2)?);
                            return Err(refused_value(
                                8,
                                format!(
                                    "snapshots row {id} (v{version}): left_out_recorded is \
                                     {other}, not 0 or 1"
                                ),
                            ));
                        }
                    },
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let stage_sets = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, snapshot_id, slice_size, num_slices, stream_bytes,
                    total_encrypted_size, key_fingerprints, compression,
                    compression_level, tar_version, {}, {}, {}, {}
             FROM stage_sets ORDER BY id",
            or_null("stage_sets", "staged_at")?,
            or_null("stage_sets", "tapectl_version")?,
            or_null("stage_sets", "tar_command")?,
            or_null("stage_sets", "decrypt_proof")?,
        ))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(StageSetRow {
                    id: r.get(0)?,
                    snapshot_id: r.get(1)?,
                    slice_size: r.get(2)?,
                    num_slices: r.get(3)?,
                    stream_bytes: r.get(4)?,
                    total_encrypted_size: r.get(5)?,
                    key_fingerprints: r.get(6)?,
                    compression: r.get(7)?,
                    compression_level: r.get(8)?,
                    tar_version: r.get(9)?,
                    staged_at: recorded_time(r, 10, "stage_sets.staged_at")?,
                    tapectl_version: r.get(11)?,
                    tar_command: r.get(12)?,
                    decrypt_proof: {
                        let proof: Option<String> = r.get(13)?;
                        if let Some(p) = &proof {
                            if !serde_json::from_str::<serde_json::Value>(p)
                                .is_ok_and(|v| v.is_array())
                            {
                                let id: i64 = r.get(0)?;
                                return Err(refused_value(
                                    13,
                                    format!(
                                        "stage_sets row {id}: decrypt_proof is not a JSON array"
                                    ),
                                ));
                            }
                        }
                        proof
                    },
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let slices = {
        let mut stmt = conn.prepare(
            "SELECT id, stage_set_id, slice_number, size_bytes, encrypted_bytes,
                    sha256_plain, sha256_encrypted, continues
             FROM stage_slices ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SliceRow {
                    id: r.get(0)?,
                    stage_set_id: r.get(1)?,
                    slice_number: r.get(2)?,
                    size_bytes: r.get(3)?,
                    encrypted_bytes: r.get(4)?,
                    sha256_plain: r.get(5)?,
                    sha256_encrypted: r.get(6)?,
                    continues: {
                        // SQLite reads any non-zero integer as true: a value
                        // outside 0 and 1 is refused naming the row (§1.4;
                        // #595 5-C2).
                        let (id, set, number): (i64, i64, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                        match r.get::<_, i64>(7)? {
                            0 => false,
                            1 => true,
                            other => {
                                return Err(refused_value(
                                    7,
                                    format!(
                                        "stage_slices row {id} (stage set {set}, slice \
                                         {number}): continues is {other}, not 0 or 1"
                                    ),
                                ))
                            }
                        }
                    },
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };

    let cat = OnTapeCatalog {
        tenants,
        units,
        snapshots,
        stage_sets,
        slices,
        files: Vec::new(),
    };
    Ok((conn, cat))
}

/// A value outside a column's allowed set (§1.4), as the error of the row
/// that holds it.
fn refused_value(column: usize, why: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Null, why.into())
}

/// A recorded time in the catalog's own form (`YYYY-MM-DD HH:MM:SS`, UTC), or
/// `None`. Text of any other form is an absence, as for every date read from
/// a tape (`format::catalog_timestamp`): not guessed at, and no reason to
/// refuse a tape.
fn recorded_time(
    r: &rusqlite::Row<'_>,
    column: usize,
    name: &str,
) -> rusqlite::Result<Option<String>> {
    let text: Option<String> = r.get(column)?;
    let known = text.filter(|t| {
        let well_formed = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").is_ok();
        if !well_formed {
            tracing::warn!(column = name, value = %t, "catalog.db: not a time; taken as not recorded");
        }
        well_formed
    });
    Ok(known)
}

/// What the version `snapshot_id` left out, whole, in the order the writing
/// catalog listed it: only for a version this file says is recorded
/// ([`SnapshotRow::left_out_recorded`]). A row the writer never makes (its
/// reason, its kind or its path's escape) is refused, naming it.
pub fn left_out(
    conn: &Connection,
    snapshot_id: i64,
) -> Result<Vec<super::snapshot_left_out::LeftOut>> {
    super::snapshot_left_out::load(conn, snapshot_id)
        .map_err(|e| TapectlError::Other(format!("catalog.db snapshot_left_out: {e}")))
}

/// Build the filtered `catalog.db` for exactly `stage_set_ids` (this write's
/// stage sets) at `out_path`, overwriting any stale file left by a prior
/// attempt at the same session directory. Never mutates `conn`.
///
/// The schema version is read from `PRAGMA user_version` on the SOURCE
/// connection — never `meta.schema_version`, a relic frozen at `'1'` while
/// the real level has moved on (issue #61) — and stamped onto the output
/// database's own `PRAGMA user_version` so the operator can tell which
/// generation of `tapectl.db`'s schema this snapshot was taken from. This is
/// documented to the operator in `RECOVERY.md` and must keep being written.
pub fn write(conn: &Connection, stage_set_ids: &[i64], out_path: &Path) -> Result<()> {
    if out_path.exists() {
        std::fs::remove_file(out_path)?;
    }

    let out = open_output(out_path)?;
    fill(conn, stage_set_ids, &out)
}

/// Open the output file for a build that nothing has to survive (issue
/// #399): no rollback journal, no syncs. The file is throwaway — `volume
/// write` tars and age-encrypts it into the operator envelope, and a new
/// session rebuilds it from the catalog after a crash — so SQLite's
/// durability work buys nothing here. With the defaults (`journal_mode =
/// DELETE`, `synchronous = FULL`) every commit cost about four fsyncs on the
/// staging disk, while the cartridge sat loaded and idle.
fn open_output(out_path: &Path) -> Result<Connection> {
    let out = Connection::open(out_path)?;
    // Both before any transaction: SQLite cannot change the journal mode
    // inside one.
    out.pragma_update(None, "journal_mode", "OFF")?;
    out.pragma_update(None, "synchronous", "OFF")?;
    Ok(out)
}

/// The rows of [`write`], into an already-open `out`: the schema, the
/// `user_version` stamp and every row, in ONE transaction with one prepared
/// INSERT per table (issue #399). It used to be one autocommit per row —
/// about 100 rows/s, so ~5 hours for L6-0001's ~181k `files` rows.
///
/// Nothing pins this file's bytes; `read` and `catalog rebuild` read it by
/// content, and `volume-format-v3.md` §1.4 specifies its shape.
pub(crate) fn fill(conn: &Connection, stage_set_ids: &[i64], out: &Connection) -> Result<()> {
    let tx = out.unchecked_transaction()?;
    tx.execute_batch(SCHEMA)?;

    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    tx.execute(&format!("PRAGMA user_version = {user_version}"), [])?;
    tx.execute(
        &format!("PRAGMA application_id = {}", crate::db::APPLICATION_ID),
        [],
    )?;

    if !stage_set_ids.is_empty() {
        copy_rows(conn, stage_set_ids, &tx)?;
    }
    tx.commit()?;
    Ok(())
}

/// Every table's rows for `stage_set_ids`, from `conn` into `out` — called
/// only inside [`fill`]'s transaction.
fn copy_rows(conn: &Connection, stage_set_ids: &[i64], out: &Connection) -> Result<()> {
    let ph = || {
        (0..stage_set_ids.len())
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",")
    };

    // stage_sets: the given ids, verbatim, but that a staging which does not
    // say which tapectl made it says neither when nor how. `stage create` has
    // recorded the version beside the time since 2.5.0; a `staged_at` alone
    // is a staging of before it or, in a catalog 2.4.0 or earlier rebuilt,
    // the day of that rebuild, which must never reach a tape as the
    // staging's.
    {
        let sql = format!(
            "SELECT id, snapshot_id, slice_size, num_slices, stream_bytes, total_encrypted_size,
                    key_fingerprints, compression, compression_level, tar_version,
                    CASE WHEN tapectl_version IS NOT NULL THEN staged_at END,
                    tapectl_version,
                    CASE WHEN tapectl_version IS NOT NULL THEN tar_command END,
                    decrypt_proof
             FROM stage_sets WHERE id IN ({})",
            ph()
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut insert = out.prepare(
            "INSERT INTO stage_sets (id, snapshot_id, slice_size, num_slices, stream_bytes,
                                     total_encrypted_size, key_fingerprints, compression,
                                     compression_level, tar_version, staged_at,
                                     tapectl_version, tar_command, decrypt_proof)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        let mut rows = stmt.query(params_from_iter(stage_set_ids.iter()))?;
        while let Some(row) = rows.next()? {
            let values: Vec<rusqlite::types::Value> = (0..14)
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<_>>()?;
            insert.execute(params_from_iter(values))?;
        }
    }

    // snapshots reachable from those stage_sets.
    {
        let sql = format!(
            "SELECT DISTINCT s.id, s.unit_id, s.version, s.snapshot_type, s.source_path, s.total_size, s.file_count,
                    s.taken_at, s.left_out_recorded
             FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE ss.id IN ({})",
            ph()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(stage_set_ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut insert = out.prepare(
            "INSERT INTO snapshots (id, unit_id, version, snapshot_type, source_path, total_size, file_count,
                                    taken_at, left_out_recorded)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for r in rows {
            let (
                id,
                unit_id,
                version,
                snapshot_type,
                source_path,
                total_size,
                file_count,
                taken_at,
                left_out_recorded,
            ) = r?;
            insert.execute(rusqlite::params![
                id,
                unit_id,
                version,
                snapshot_type,
                source_path,
                total_size,
                file_count,
                taken_at,
                left_out_recorded
            ])?;
        }
    }

    // units reachable from those snapshots.
    {
        let sql = format!(
            "SELECT DISTINCT u.id, u.uuid, u.name, u.tenant_id, u.status
             FROM units u
             JOIN snapshots s ON s.unit_id = u.id
             JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE ss.id IN ({})",
            ph()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(stage_set_ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut insert = out.prepare(
            "INSERT INTO units (id, uuid, name, tenant_id, status) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for r in rows {
            let (id, uuid, name, tenant_id, status) = r?;
            insert.execute(rusqlite::params![id, uuid, name, tenant_id, status])?;
        }
    }

    // tenants owning those units — name only. A `tenants` row carries no key
    // material (keys live on `encryption_keys` and, privately, under
    // `keys/`), so this is ownership, not secrets. Without it a rebuild has
    // to decrypt every tenant envelope just to learn who owns what.
    {
        let sql = format!(
            "SELECT DISTINCT t.id, t.name
             FROM tenants t
             JOIN units u ON u.tenant_id = t.id
             JOIN snapshots s ON s.unit_id = u.id
             JOIN stage_sets ss ON ss.snapshot_id = s.id
             WHERE ss.id IN ({})",
            ph()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(stage_set_ids.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut insert = out.prepare("INSERT INTO tenants (id, name) VALUES (?1, ?2)")?;
        for r in rows {
            let (id, name) = r?;
            insert.execute(rusqlite::params![id, name])?;
        }
    }

    // stage_slices for those stage_sets.
    {
        let sql = format!(
            "SELECT id, stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain,
                    sha256_encrypted, continues
             FROM stage_slices WHERE stage_set_id IN ({})",
            ph()
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut insert = out.prepare(
            "INSERT INTO stage_slices (id, stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted, continues)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut rows = stmt.query(params_from_iter(stage_set_ids.iter()))?;
        while let Some(row) = rows.next()? {
            let values: Vec<rusqlite::types::Value> = (0..8)
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<_>>()?;
            insert.execute(params_from_iter(values))?;
        }
    }

    // The per-file rows: the catalog's own `paths` + `file_versions`,
    // verbatim and under the catalog's own ids, for the versions those stage
    // sets hold. `paths` gets only the paths this tape's rows name — the
    // versions' `file_versions`, and the stagings' `stage_files`, whose
    // members and hard-link targets the catalog interned too (the unit's
    // root `.` among them) — never a unit's other versions'. A version's
    // rows go in `path_id` order: the order the catalog first interned each
    // path, which is walk order for a unit's first version; in a later
    // version, paths new to the unit follow all earlier ones.
    let versions = format!("SELECT snapshot_id FROM stage_sets WHERE id IN ({})", ph());
    {
        let sets = ph();
        let sql = format!(
            "SELECT p.id, p.unit_id, p.path FROM paths p
             WHERE p.id IN (SELECT fv.path_id FROM file_versions fv
                             WHERE fv.snapshot_id IN ({versions})
                            UNION
                            SELECT f.path_id FROM stage_files f
                             WHERE f.stage_set_id IN ({sets})
                            UNION
                            SELECT f.link_path_id FROM stage_files f
                             WHERE f.stage_set_id IN ({sets}) AND f.link_path_id IS NOT NULL)
             ORDER BY p.id"
        );
        let ids = stage_set_ids
            .iter()
            .chain(stage_set_ids)
            .chain(stage_set_ids);
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(ids), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut insert =
            out.prepare("INSERT INTO paths (id, unit_id, path) VALUES (?1, ?2, ?3)")?;
        for r in rows {
            let (id, unit_id, path) = r?;
            insert.execute(rusqlite::params![id, unit_id, path])?;
        }
    }
    {
        let sql = format!(
            "SELECT snapshot_id, path_id, kind, size_bytes, mtime_ns, sha256, link_target
             FROM file_versions
             WHERE snapshot_id IN ({versions})
             ORDER BY snapshot_id, path_id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(stage_set_ids.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut insert = out.prepare(
            "INSERT INTO file_versions (snapshot_id, path_id, kind, size_bytes, mtime_ns,
                                        sha256, link_target)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for r in rows {
            let (snapshot_id, path_id, kind, size_bytes, mtime_ns, sha256, link_target) = r?;
            insert.execute(rusqlite::params![
                snapshot_id,
                path_id,
                kind,
                size_bytes,
                mtime_ns,
                sha256,
                link_target
            ])?;
        }
    }

    // What each version left out, for the versions whose list is recorded
    // whole: rows beside a flag of 0 (a snapshot of before 2.5.0) are not
    // known to be all of it, so the tape says nothing of that version.
    {
        let sql = format!(
            "SELECT l.snapshot_id, l.seq, l.reason, l.pattern, l.path, l.kind, l.files, l.bytes
             FROM snapshot_left_out l JOIN snapshots s ON s.id = l.snapshot_id
             WHERE s.left_out_recorded = 1 AND l.snapshot_id IN ({versions})
             ORDER BY l.snapshot_id, l.seq"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut insert = out.prepare(
            "INSERT INTO snapshot_left_out (snapshot_id, seq, reason, pattern, path, kind,
                                            files, bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut rows = stmt.query(params_from_iter(stage_set_ids.iter()))?;
        while let Some(row) = rows.next()? {
            let values: Vec<rusqlite::types::Value> = (0..8)
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<_>>()?;
            insert.execute(params_from_iter(values))?;
        }
    }

    // Each staging's file table and id map (§1.4; ADR-0012 items 265, 276):
    // the catalog's rows verbatim, in key order, streamed row by row (a
    // million members is a million rows; nothing holds them).
    for (table, columns) in [
        (
            "stage_files",
            "stage_set_id, seq, kind, slice, path_id, size, sha256, start, \"end\", link_path_id",
        ),
        ("stage_ids", "stage_set_id, kind, id, name"),
    ] {
        let n = columns.split(", ").count();
        let sql = format!(
            "SELECT {columns} FROM {table} WHERE stage_set_id IN ({}) ORDER BY {}",
            ph(),
            if table == "stage_files" {
                "stage_set_id, seq"
            } else {
                "stage_set_id, kind, id"
            }
        );
        let mut stmt = conn.prepare(&sql)?;
        let marks = (1..=n)
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut insert =
            out.prepare(&format!("INSERT INTO {table} ({columns}) VALUES ({marks})"))?;
        let mut rows = stmt.query(params_from_iter(stage_set_ids.iter()))?;
        while let Some(row) = rows.next()? {
            let values: Vec<rusqlite::types::Value> = (0..n)
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<_>>()?;
            insert.execute(params_from_iter(values))?;
        }
    }

    Ok(())
}

/// The stagings an open `catalog.db` holds a file table for, ascending.
pub fn stage_sets_with_tables(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT DISTINCT stage_set_id FROM stage_files ORDER BY 1")?;
    let ids = stmt
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<Vec<i64>, _>>()?;
    Ok(ids)
}

/// The reader of the file tables in an open `catalog.db` (§1.4): the
/// catalog's own, `db::stage_files::Query`, over the same columns, so
/// `file_table(conn)?.rows(stage_set_id)?` gives one staging's rows in
/// stream order without holding them.
pub fn file_table(conn: &Connection) -> Result<crate::db::stage_files::Query<'_>> {
    crate::db::stage_files::Query::new(conn)
}

/// `stage_set_id`'s id map in an open `catalog.db` (§1.4): every user and
/// group id its stream carries, with the name the host gave it or none.
pub fn id_map(conn: &Connection, stage_set_id: i64) -> Result<Vec<crate::idmap::IdRow>> {
    crate::db::stage_ids::load(conn, stage_set_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_unit_snapshot_stageset_slice_file(conn: &Connection, unit_name: &str) -> (i64, i64) {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active')",
            [],
        )
        .ok(); // may already exist across calls in the same test
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 't1'", [], |r| r.get(0))
            .unwrap();

        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
            rusqlite::params![unit_name, tenant_id],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp', 1, 10)",
            rusqlite::params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();

        crate::db::files::fixture::insert(
            conn,
            snap_id,
            "a.txt",
            10,
            "regular",
            Some(&"de".repeat(32)),
        );

        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
             VALUES (?1, 'staged', 1000, 1)",
            rusqlite::params![snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 10, 20, 'plainhash', 'cipherhash', '/tmp/slice')",
            rusqlite::params![ss_id],
        )
        .unwrap();

        (unit_id, ss_id)
    }

    /// `(name, declared type, notnull, default, pk)` of each column of
    /// `table`, in order.
    fn columns_of(
        conn: &Connection,
        table: &str,
    ) -> Vec<(String, String, i64, Option<String>, i64)> {
        conn.prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Every `CHECK(...)` clause of `table`'s CREATE statement, its
    /// whitespace collapsed, sorted.
    fn checks_of(conn: &Connection, table: &str) -> Vec<String> {
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        let mut checks = Vec::new();
        let mut rest = sql.as_str();
        while let Some(at) = rest.find("CHECK(") {
            let body = &rest[at..];
            let mut depth = 0;
            let mut end = body.len();
            for (i, c) in body.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            checks.push(body[..end].split_whitespace().collect::<Vec<_>>().join(" "));
            rest = &body[end..];
        }
        checks.sort();
        checks
    }

    /// Review 15 SC2-3: `SCHEMA` is a hand copy of the catalog's tables, and
    /// the baseline is frozen, so the next numbered migration must meet this
    /// test: every on-tape column is the catalog's, with its type; the four
    /// tables Appendix A.4 carries "as A.3" (`file_versions`, `stage_files`,
    /// `stage_ids`, `snapshot_left_out`) are the catalog's column for column, CHECKs included.
    /// A failure is the question "does this ride on tape?", and a yes moves
    /// on-tape bytes: a CTO decision.
    #[test]
    fn the_on_tape_schema_is_the_catalogs_own() {
        let catalog = crate::db::open_memory().unwrap();
        let on_tape = Connection::open_in_memory().unwrap();
        on_tape.execute_batch(SCHEMA).unwrap();
        let tables: Vec<String> = on_tape
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tables.len(), 10, "{tables:?}");
        for table in &tables {
            let theirs = columns_of(&catalog, table);
            assert!(!theirs.is_empty(), "the catalog has no table {table}");
            for (name, ty, ..) in columns_of(&on_tape, table) {
                let found = theirs.iter().find(|c| c.0 == name);
                assert_eq!(
                    found.map(|c| c.1.as_str()),
                    Some(ty.as_str()),
                    "on-tape {table}.{name} ({ty}) is not the catalog's column"
                );
            }
        }
        for table in [
            "file_versions",
            "stage_files",
            "stage_ids",
            "snapshot_left_out",
        ] {
            assert_eq!(
                columns_of(&on_tape, table),
                columns_of(&catalog, table),
                "{table}'s columns"
            );
            assert_eq!(
                checks_of(&on_tape, table),
                checks_of(&catalog, table),
                "{table}'s CHECKs"
            );
        }
    }

    /// The `catalog.db` schema of tapectl 2.0.0 to 2.4.0, written out: every
    /// tape written before 2.5.0 holds this, the recorded ones among them.
    const SCHEMA_2_0_0: &str = r#"
CREATE TABLE tenants (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL
);
CREATE TABLE units (
    id          INTEGER PRIMARY KEY,
    uuid        TEXT NOT NULL,
    name        TEXT NOT NULL,
    tenant_id   INTEGER NOT NULL,
    status      TEXT
);
CREATE TABLE snapshots (
    id            INTEGER PRIMARY KEY,
    unit_id       INTEGER NOT NULL,
    version       INTEGER NOT NULL,
    snapshot_type TEXT,
    source_path   TEXT,
    total_size    INTEGER,
    file_count    INTEGER
);
CREATE TABLE stage_sets (
    id                   INTEGER PRIMARY KEY,
    snapshot_id          INTEGER NOT NULL,
    slice_size           INTEGER,
    num_slices           INTEGER,
    stream_bytes         INTEGER,
    total_encrypted_size INTEGER,
    key_fingerprints     TEXT,
    compression          TEXT,
    compression_level    INTEGER,
    tar_version          TEXT
);
CREATE TABLE stage_slices (
    id               INTEGER PRIMARY KEY,
    stage_set_id     INTEGER NOT NULL,
    slice_number     INTEGER NOT NULL,
    size_bytes       INTEGER,
    encrypted_bytes  INTEGER,
    sha256_plain     TEXT,
    sha256_encrypted TEXT,
    continues        INTEGER NOT NULL DEFAULT 0 CHECK(continues IN (0, 1))
);
CREATE TABLE paths (
    id      INTEGER PRIMARY KEY,
    unit_id INTEGER NOT NULL,
    path    TEXT NOT NULL
);
CREATE TABLE file_versions (
    snapshot_id INTEGER NOT NULL,
    path_id     INTEGER NOT NULL,
    kind        INTEGER NOT NULL CHECK(kind IN (0, 1, 2, 3)),
    size_bytes  INTEGER NOT NULL,
    mtime_ns    INTEGER,
    sha256      BLOB CHECK(sha256 IS NULL
                           OR (typeof(sha256) = 'blob' AND length(sha256) = 32)),
    link_target TEXT,
    PRIMARY KEY (snapshot_id, path_id)
) WITHOUT ROWID;
CREATE TABLE stage_files (
    stage_set_id INTEGER NOT NULL,
    seq          INTEGER NOT NULL CHECK(seq >= 0),
    kind         TEXT NOT NULL CHECK(kind IN ('f','d','l','h','p','c','b')),
    slice        INTEGER NOT NULL CHECK(slice >= 1),
    path_id      INTEGER NOT NULL,
    size         INTEGER NOT NULL CHECK(size >= 0),
    sha256       BLOB CHECK(sha256 IS NULL
                            OR (typeof(sha256) = 'blob' AND length(sha256) = 32)),
    start        INTEGER NOT NULL CHECK(start >= 0),
    "end"        INTEGER NOT NULL CHECK("end" > start),
    link_path_id INTEGER,
    CHECK((kind = 'h') = (link_path_id IS NOT NULL)),
    CHECK((kind IN ('f','h')) = (sha256 IS NOT NULL)),
    PRIMARY KEY (stage_set_id, seq)
) WITHOUT ROWID;
CREATE TABLE stage_ids (
    stage_set_id INTEGER NOT NULL,
    kind         TEXT NOT NULL CHECK(kind IN ('u','g')),
    id           INTEGER NOT NULL CHECK(id >= 0 AND id <= 4294967295),
    name         TEXT CHECK(name IS NULL OR name <> ''),
    PRIMARY KEY (stage_set_id, kind, id)
) WITHOUT ROWID;
"#;

    /// `unit-a` with every fact 2.5.0 records, as `snapshot create` and
    /// `stage create` leave it: `(snapshot id, stage set id)`.
    fn with_every_fact(conn: &Connection) -> (i64, i64) {
        let (_unit, ss) = insert_unit_snapshot_stageset_slice_file(conn, "unit-a");
        let snap = snapshot_of(conn, ss);
        conn.execute_batch(&format!(
            "UPDATE snapshots SET taken_at = '2020-02-03 04:05:06', left_out_recorded = 1
              WHERE id = {snap};
             UPDATE stage_sets SET staged_at = '2020-02-04 05:06:07', tapectl_version = '2.5.0',
                    tar_command = '\"tar\" \"--create\"', decrypt_proof = '[\"age1pq1x\"]'
              WHERE id = {ss};
             INSERT INTO snapshot_left_out VALUES
                 ({snap}, 0, 'pattern', '*.iso', 'a\\tb.iso', 'file', 1, 4),
                 ({snap}, 1, 'pattern', 'cache/', 'cache', 'folder', 2, 6),
                 ({snap}, 2, 'socket', NULL, 's.sock', 'file', 1, 0);"
        ))
        .unwrap();
        (snap, ss)
    }

    /// 2.5.0: when the version was taken, what it left out, and when, by
    /// which tapectl and how its staging was made go on the tape and come
    /// back, exactly as the catalog holds them.
    #[test]
    fn the_facts_a_catalog_recorded_round_trip() {
        let conn = crate::db::open_memory().unwrap();
        let (snap, ss) = with_every_fact(&conn);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("catalog.db");
        write(&conn, &[ss], &p).unwrap();
        let (on_tape, cat) = read_all_but_files(&p).unwrap();
        assert_eq!(
            cat.snapshots[0].taken_at.as_deref(),
            Some("2020-02-03 04:05:06")
        );
        assert!(cat.snapshots[0].left_out_recorded);
        let rows = left_out(&on_tape, snap).unwrap();
        assert_eq!(
            rows,
            crate::db::snapshot_left_out::load(&conn, snap).unwrap()
        );
        assert_eq!(rows.len(), 3);
        let set = &cat.stage_sets[0];
        assert_eq!(set.staged_at.as_deref(), Some("2020-02-04 05:06:07"));
        assert_eq!(set.tapectl_version.as_deref(), Some("2.5.0"));
        assert_eq!(set.tar_command.as_deref(), Some("\"tar\" \"--create\""));
        assert_eq!(set.decrypt_proof.as_deref(), Some("[\"age1pq1x\"]"));
    }

    /// Nothing left out is a fact of its own, and is stated: the flag with
    /// no row.
    #[test]
    fn a_version_that_left_nothing_out_says_so() {
        let conn = crate::db::open_memory().unwrap();
        let (snap, ss) = with_every_fact(&conn);
        conn.execute("DELETE FROM snapshot_left_out", []).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("catalog.db");
        write(&conn, &[ss], &p).unwrap();
        let (on_tape, cat) = read_all_but_files(&p).unwrap();
        assert!(cat.snapshots[0].left_out_recorded);
        assert!(left_out(&on_tape, snap).unwrap().is_empty());
    }

    /// The rule of the whole change: what the catalog did not record is not
    /// on the tape. A catalog of before 2.5.0 holds two things that look
    /// recorded and are not: a `staged_at` (in one 2.4.0 rebuilt, the day of
    /// the rebuild) and left-out rows nobody said were all of them. Neither
    /// is written, whatever else the row holds.
    #[test]
    fn a_fact_the_catalog_did_not_record_is_not_on_the_tape() {
        let conn = crate::db::open_memory().unwrap();
        let (_snap, ss) = with_every_fact(&conn);
        conn.execute_batch(
            "UPDATE snapshots SET taken_at = NULL, left_out_recorded = 0;
             UPDATE stage_sets SET tapectl_version = NULL, decrypt_proof = NULL;",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        for origin in ["staged", "rebuilt"] {
            conn.execute("UPDATE stage_sets SET origin = ?1", [origin])
                .unwrap();
            let p = dir.path().join(format!("{origin}.db"));
            write(&conn, &[ss], &p).unwrap();
            let on_tape = Connection::open(&p).unwrap();
            let said: String = on_tape
                .query_row(
                    "SELECT quote(s.taken_at) || quote(s.left_out_recorded) || quote(ss.staged_at)
                            || quote(ss.tapectl_version) || quote(ss.tar_command)
                            || quote(ss.decrypt_proof)
                            || (SELECT COUNT(*) FROM snapshot_left_out)
                       FROM snapshots s JOIN stage_sets ss ON ss.snapshot_id = s.id",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(said, "NULL0NULLNULLNULLNULL0", "{origin}");
        }
        let held: i64 = conn
            .query_row("SELECT COUNT(*) FROM snapshot_left_out", [], |r| r.get(0))
            .unwrap();
        assert_eq!(held, 3, "positive control: the catalog has the rows");
    }

    /// The control for every tape written before 2.5.0: a file of the 2.0.0
    /// schema, written out here and not derived from [`SCHEMA`], is read, not
    /// refused, and says of every new fact that it is not recorded.
    #[test]
    fn a_catalog_db_of_the_2_0_0_schema_reads_with_nothing_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("catalog.db");
        let old = Connection::open(&p).unwrap();
        old.execute_batch(SCHEMA_2_0_0).unwrap();
        old.execute_batch(&format!(
            "PRAGMA application_id = {}; PRAGMA user_version = 1;
             INSERT INTO tenants VALUES (1, 't1');
             INSERT INTO units VALUES (1, 'u-uuid', 'unit-a', 1, 'active');
             INSERT INTO snapshots VALUES (1, 1, 1, 'full', '/tmp', 10, 1);
             INSERT INTO stage_sets VALUES (1, 1, 1000, 1, 10240, 20, NULL, 'none', NULL,
                                            'tar (GNU tar) 1.35');
             INSERT INTO stage_slices VALUES (1, 1, 1, 10, 20, 'p', 'e', 0);
             INSERT INTO paths VALUES (1, 1, 'a.txt');
             INSERT INTO file_versions VALUES (1, 1, 1, 10, 0, NULL, NULL);",
            crate::db::APPLICATION_ID
        ))
        .unwrap();
        for (table, column) in [
            ("snapshots", "taken_at"),
            ("snapshots", "left_out_recorded"),
            ("stage_sets", "staged_at"),
            ("stage_sets", "tapectl_version"),
            ("stage_sets", "tar_command"),
            ("stage_sets", "decrypt_proof"),
        ] {
            assert!(
                !has_column(&old, table, column).unwrap(),
                "{table}.{column}"
            );
        }
        assert!(!has_table(&old, "snapshot_left_out").unwrap());
        drop(old);

        let cat = read(&p).expect("a sound older tape is never refused");
        assert_eq!(cat.files.len(), 1);
        assert_eq!(
            cat.stage_sets[0].tar_version.as_deref(),
            Some("tar (GNU tar) 1.35"),
            "what it does say is read"
        );
        assert_eq!(cat.snapshots[0].taken_at, None);
        assert!(!cat.snapshots[0].left_out_recorded);
        let set = &cat.stage_sets[0];
        assert_eq!(
            (
                &set.staged_at,
                &set.tapectl_version,
                &set.tar_command,
                &set.decrypt_proof
            ),
            (&None, &None, &None, &None)
        );
    }

    /// A value no writer makes: a flag outside 0 and 1, a reason, a kind or a
    /// path outside the allowed set and a proof that is no array are refused,
    /// naming the row (§1.4); a date that is none is an absence, not a reason
    /// to refuse the tape.
    #[test]
    fn a_bad_new_value_is_refused_naming_the_row_and_a_bad_date_is_none() {
        let conn = crate::db::open_memory().unwrap();
        let (snap, ss) = with_every_fact(&conn);
        let dir = tempfile::tempdir().unwrap();
        let edited = |n: usize, edit: &str| {
            let p = dir.path().join(format!("{n}.db"));
            write(&conn, &[ss], &p).unwrap();
            Connection::open(&p)
                .unwrap()
                .execute_batch(&format!("PRAGMA ignore_check_constraints = 1; {edit};"))
                .unwrap();
            read_all_but_files(&p)
        };
        for (n, (edit, needle)) in [
            (
                "UPDATE snapshots SET left_out_recorded = 2",
                "left_out_recorded is 2",
            ),
            (
                "UPDATE stage_sets SET decrypt_proof = '{}'",
                "decrypt_proof is not a JSON array",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let err = edited(n, edit).unwrap_err().to_string();
            assert!(err.contains(needle), "{edit}: {err}");
        }
        for (n, (edit, needle)) in [
            ("UPDATE snapshot_left_out SET reason = 'size'", "size"),
            ("UPDATE snapshot_left_out SET kind = 'device'", "device"),
            ("UPDATE snapshot_left_out SET path = 'a\\qb'", "not escaped"),
        ]
        .into_iter()
        .enumerate()
        {
            let (on_tape, _) = edited(10 + n, edit).unwrap();
            let err = left_out(&on_tape, snap).unwrap_err().to_string();
            assert!(
                err.contains("catalog.db snapshot_left_out") && err.contains(needle),
                "{edit}: {err}"
            );
        }
        let (_, cat) = edited(
            20,
            "UPDATE snapshots SET taken_at = 'last tuesday';
             UPDATE stage_sets SET staged_at = ''",
        )
        .unwrap();
        assert_eq!(cat.snapshots[0].taken_at, None);
        assert_eq!(cat.stage_sets[0].staged_at, None);
        assert_eq!(cat.stage_sets[0].tapectl_version.as_deref(), Some("2.5.0"));
    }

    #[test]
    fn snapshot_covers_only_the_given_stage_sets() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit_a, ss_a) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let (_unit_b, ss_b) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-b");

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[ss_a], &out_path).unwrap();

        let out = Connection::open(&out_path).unwrap();
        let names: Vec<String> = out
            .prepare("SELECT name FROM units ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(names, vec!["unit-a".to_string()]);
        assert!(!names.contains(&"unit-b".to_string()));

        let ss_ids: Vec<i64> = out
            .prepare("SELECT id FROM stage_sets")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(ss_ids, vec![ss_a]);
        assert!(!ss_ids.contains(&ss_b));
    }

    /// Review finding 2 (2026-09-11): the three facts a rebuild could not
    /// get from the old subset — who owns the unit, the escrow receipt, and
    /// the plaintext hash — ride along now.
    #[test]
    fn snapshot_carries_tenants_receipts_and_plain_hashes() {
        let conn = crate::db::open_memory().unwrap();
        let (unit_id, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        conn.execute(
            "UPDATE stage_sets SET key_fingerprints = ?1 WHERE id = ?2",
            rusqlite::params![r#"["age1alice","age1escrow"]"#, ss_id],
        )
        .unwrap();
        let owner: String = conn
            .query_row(
                "SELECT t.name FROM tenants t JOIN units u ON u.tenant_id = t.id WHERE u.id = ?1",
                rusqlite::params![unit_id],
                |r| r.get(0),
            )
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[ss_id], &out_path).unwrap();
        let out = Connection::open(&out_path).unwrap();

        let (tenant_name, tenant_count): (String, i64) = out
            .query_row(
                "SELECT (SELECT t.name FROM tenants t JOIN units u ON u.tenant_id = t.id LIMIT 1),
                        (SELECT COUNT(*) FROM tenants)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tenant_name, owner);
        assert_eq!(tenant_count, 1);

        let receipt: Option<String> = out
            .query_row("SELECT key_fingerprints FROM stage_sets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(receipt.as_deref(), Some(r#"["age1alice","age1escrow"]"#));

        let plain: String = out
            .query_row("SELECT sha256_plain FROM stage_slices", [], |r| r.get(0))
            .unwrap();
        assert_eq!(plain, "plainhash");
    }

    /// Issue #399: the build is ONE transaction, whatever the row count. It
    /// used to be one autocommit per row — about four fsyncs each, ~100
    /// rows/s on the staging disk, so ~5 h for L6-0001's ~181k file rows
    /// while the cartridge sat loaded. Counted with SQLite's commit hook on
    /// the output connection: deterministic, unlike a timing bound.
    #[test]
    fn the_build_commits_once_whatever_the_row_count() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        const FILES: usize = 500;
        let conn = crate::db::open_memory().unwrap();
        let (_unit, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let snap_id: i64 = conn
            .query_row(
                "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                [ss_id],
                |r| r.get(0),
            )
            .unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            crate::db::files::insert_version(
                &tx,
                snap_id,
                (0..FILES).map(|i| {
                    Ok(crate::db::files::FileEntry {
                        path: format!("dir/f{i:04}"),
                        kind: crate::db::files::FileKind::Regular,
                        size_bytes: 1,
                        mtime_ns: None,
                        sha256: Some([0x11; 32]),
                        link_target: None,
                    })
                }),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let mut out = Connection::open(dir.path().join("catalog.db")).unwrap();
        let commits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&commits);
        out.commit_hook(Some(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        }))
        .unwrap();

        fill(&conn, &[ss_id], &out).unwrap();

        let rows: i64 = out
            .query_row("SELECT COUNT(*) FROM file_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, FILES as i64 + 1, "positive control: every row landed");
        assert_eq!(
            commits.load(Ordering::SeqCst),
            1,
            "the catalog.db build must commit once, not once per row"
        );
    }

    /// Issue #399: the throwaway output file is written with no rollback
    /// journal and no syncs — it is tarred and age-encrypted, and a new
    /// session rebuilds it after a crash. Both settings belong to the
    /// connection, not the file, so they are read off the connection
    /// `write` builds through.
    #[test]
    fn the_output_connection_keeps_no_journal_and_never_syncs() {
        let dir = tempfile::tempdir().unwrap();
        let out = open_output(&dir.path().join("catalog.db")).unwrap();
        let mode: String = out
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = out
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "off");
        assert_eq!(sync, 0);
    }

    #[test]
    fn user_version_is_taken_from_pragma_not_meta_schema_version() {
        let conn = crate::db::open_memory().unwrap();
        let expected: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[], &out_path).unwrap();

        let out = Connection::open(&out_path).unwrap();
        let got: i64 = out
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(got, expected);
    }

    /// `write` then `read` round-trips typed rows for a fixture spanning two
    /// units across two tenants — the shape `catalog rebuild` actually reads.
    #[test]
    fn write_then_read_round_trips_typed_rows_across_two_tenants() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit_a, ss_a) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t2', 0, 'active')",
            [],
        )
        .unwrap();
        let t2_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 't2'", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('unit-b', 'unit-b', ?1, 'mtime_size', 1, 'active')",
            rusqlite::params![t2_id],
        )
        .unwrap();
        let unit_b_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 1, 'staged', '/tmp/b', 1, 20)",
            rusqlite::params![unit_b_id],
        )
        .unwrap();
        let snap_b_id = conn.last_insert_rowid();
        crate::db::files::fixture::insert(
            &conn,
            snap_b_id,
            "b.txt",
            20,
            "regular",
            Some(&"be".repeat(32)),
        );
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
             VALUES (?1, 'staged', 2000, 1)",
            rusqlite::params![snap_b_id],
        )
        .unwrap();
        let ss_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted, staging_path)
             VALUES (?1, 1, 20, 30, 'plainhash2', 'cipherhash2', '/tmp/slice2')",
            rusqlite::params![ss_b],
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[ss_a, ss_b], &out_path).unwrap();

        let cat = read(&out_path).unwrap();
        assert_eq!(cat.tenants.len(), 2);
        assert_eq!(cat.units.len(), 2);
        assert_eq!(cat.snapshots.len(), 2);
        assert_eq!(cat.stage_sets.len(), 2);
        assert_eq!(cat.slices.len(), 2);
        assert_eq!(cat.files.len(), 2);

        let unit_a = cat.units.iter().find(|u| u.name == "unit-a").unwrap();
        let unit_b = cat.units.iter().find(|u| u.name == "unit-b").unwrap();
        assert_ne!(unit_a.tenant_id, unit_b.tenant_id);
        let tenant_names: Vec<&str> = cat.tenants.iter().map(|t| t.name.as_str()).collect();
        assert!(tenant_names.contains(&"t1"));
        assert!(tenant_names.contains(&"t2"));

        let ss_for_a = cat
            .stage_sets
            .iter()
            .find(|s| s.id == ss_a)
            .expect("stage set a present");
        assert!(ss_for_a.key_fingerprints.is_none());
        let slice_for_a = cat
            .slices
            .iter()
            .find(|s| s.stage_set_id == ss_a)
            .expect("slice a present");
        assert_eq!(slice_for_a.sha256_plain.as_deref(), Some("plainhash"));
    }

    fn snapshot_of(conn: &Connection, ss_id: i64) -> i64 {
        conn.query_row(
            "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
            [ss_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn entry(path: &str, kind: FileKind, link_target: Option<&str>) -> FileEntry {
        FileEntry {
            path: path.into(),
            kind,
            size_bytes: if kind == FileKind::Dir { 0 } else { 7 },
            mtime_ns: Some(1_788_264_000_000_000_000),
            sha256: (kind == FileKind::Regular).then_some([0xAB; 32]),
            link_target: link_target.map(str::to_string),
        }
    }

    /// ADR-0012 item 258(d): a `catalog.db` of any shape but the one this
    /// tapectl writes is refused, by both readers, naming what was found.
    /// The shapes tapectl wrote before 1.1.0 (`files` for the per-file rows;
    /// before 2026-09-11 also no `tenants`, no `key_fingerprints` and no
    /// `sha256_plain`) are among them, as is a current file with one marker
    /// removed or a stray `files` table added.
    #[test]
    fn a_catalog_db_of_any_other_shape_is_refused_naming_what_was_found() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit_a, ss_a) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let dir = tempfile::tempdir().unwrap();
        const FILES: &str = "CREATE TABLE files (
                                 id INTEGER PRIMARY KEY, snapshot_id INTEGER NOT NULL,
                                 path TEXT NOT NULL, size_bytes INTEGER, sha256 TEXT,
                                 modified_at TEXT, is_directory INTEGER);";
        let before_1_1 = format!("DROP TABLE file_versions; DROP TABLE paths; {FILES}");
        let before_09_11 = format!(
            "{before_1_1} DROP TABLE tenants;
             ALTER TABLE stage_sets DROP COLUMN key_fingerprints;
             ALTER TABLE stage_slices DROP COLUMN sha256_plain;"
        );
        let cases: Vec<(&str, String, Vec<&str>)> = vec![
            (
                "before_1_1.db",
                before_1_1.clone(),
                vec![
                    "no `paths` table",
                    "no `file_versions` table",
                    "a `files` table",
                ],
            ),
            (
                "before_09_11.db",
                before_09_11,
                vec![
                    "no `tenants` table",
                    "no `stage_sets.key_fingerprints` column",
                    "no `stage_slices.sha256_plain` column",
                    "no `paths` table",
                    "a `files` table",
                ],
            ),
            (
                "no_tenants.db",
                "DROP TABLE tenants;".into(),
                vec!["no `tenants` table"],
            ),
            (
                "no_receipts.db",
                "ALTER TABLE stage_sets DROP COLUMN key_fingerprints;".into(),
                vec!["no `stage_sets.key_fingerprints` column"],
            ),
            (
                "no_plain_hashes.db",
                "ALTER TABLE stage_slices DROP COLUMN sha256_plain;".into(),
                vec!["no `stage_slices.sha256_plain` column"],
            ),
            ("and_files.db", FILES.into(), vec!["a `files` table"]),
            (
                "no_paths.db",
                "DROP TABLE paths;".into(),
                vec!["no `paths` table"],
            ),
        ];
        for (name, sql, needles) in cases {
            let p = dir.path().join(name);
            write(&conn, &[ss_a], &p).unwrap();
            Connection::open(&p).unwrap().execute_batch(&sql).unwrap();
            for err in [
                read(&p).unwrap_err().to_string(),
                read_all_but_files(&p).unwrap_err().to_string(),
            ] {
                assert!(
                    err.contains("catalog.db is not the shape this tapectl writes"),
                    "{name}: {err}"
                );
                for needle in &needles {
                    assert!(err.contains(needle), "{name}: {needle:?} not in {err}");
                }
            }
        }
        // The positive control: the file `write` makes is read.
        let p = dir.path().join("current.db");
        write(&conn, &[ss_a], &p).unwrap();
        assert_eq!(read(&p).unwrap().files.len(), 1);
    }

    /// ADR-0012 2026-10-12 item 48 (#381's on-tape half): the file records
    /// each entry exactly as the catalog holds it — kind, link target, the
    /// raw hash and the nanosecond mtime — so a rebuild keeps them.
    #[test]
    fn generation_3_records_each_kind_and_link_target() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let snap_id = snapshot_of(&conn, ss_id);
        let written = vec![
            entry("docs", FileKind::Dir, None),
            entry("docs/b.bin", FileKind::Regular, None),
            entry("docs/latest", FileKind::Symlink, Some("b.bin")),
            entry("docs/pipe", FileKind::Special, None),
        ];
        for e in &written {
            crate::db::files::fixture::insert_entry(&conn, snap_id, e.clone());
        }
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[ss_id], &out_path).unwrap();

        let cat = read(&out_path).unwrap();
        let entries: Vec<FileEntry> = cat.files.iter().map(|f| f.entry.clone()).collect();
        let mut expected = vec![FileEntry {
            path: "a.txt".into(),
            kind: FileKind::Regular,
            size_bytes: 10,
            mtime_ns: None,
            sha256: Some([0xde; 32]),
            link_target: None,
        }];
        expected.extend(written.iter().cloned());
        assert_eq!(entries, expected);
    }

    /// `paths` carries only the paths of the versions on this tape, under
    /// the catalog's own ids: a unit's other versions are not on it.
    #[test]
    fn paths_carry_only_the_written_versions_paths() {
        let conn = crate::db::open_memory().unwrap();
        let (unit_id, ss_v1) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let v1 = snapshot_of(&conn, ss_v1);
        crate::db::files::fixture::insert(&conn, v1, "only-in-v1", 1, "regular", None);
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, 2, 'staged', '/tmp', 2, 10)",
            [unit_id],
        )
        .unwrap();
        let v2 = conn.last_insert_rowid();
        crate::db::files::fixture::insert(&conn, v2, "a.txt", 10, "regular", None);
        crate::db::files::fixture::insert(&conn, v2, "only-in-v2", 1, "regular", None);
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
             VALUES (?1, 'staged', 1000, 1)",
            [v2],
        )
        .unwrap();
        let ss_v2 = conn.last_insert_rowid();

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &[ss_v2], &out_path).unwrap();

        let catalog_ids: Vec<(i64, String)> = conn
            .prepare("SELECT id, path FROM paths WHERE path IN ('a.txt', 'only-in-v2') ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let on_tape: Vec<(i64, String)> = Connection::open(&out_path)
            .unwrap()
            .prepare("SELECT id, path FROM paths ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(on_tape, catalog_ids);
        let cat = read(&out_path).unwrap();
        assert!(cat.files.iter().all(|f| f.snapshot_id == v2));
        assert_eq!(cat.files.len(), 2);
    }

    /// A value the writer never records is refused, naming
    /// the row, not guessed at. The file's own CHECKs stop most hand edits;
    /// a file built without them must still not be misread.
    #[test]
    fn a_bad_kind_or_hash_on_tape_is_refused_naming_the_row() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let dir = tempfile::tempdir().unwrap();
        for (name, edit, needle) in [
            (
                "kind.db",
                "UPDATE file_versions SET kind = 7",
                "kind Integer(7)",
            ),
            (
                "hash.db",
                "UPDATE file_versions SET sha256 = x'00'",
                "a 1-byte blob",
            ),
            (
                "hextext.db",
                "UPDATE file_versions SET sha256 = 'abcd'",
                "sha256 is not 32 bytes",
            ),
        ] {
            let p = dir.path().join(name);
            write(&conn, &[ss_id], &p).unwrap();
            let out = Connection::open(&p).unwrap();
            out.execute_batch(&format!("PRAGMA ignore_check_constraints = 1; {edit};"))
                .unwrap();
            drop(out);
            let err = read(&p).unwrap_err().to_string();
            assert!(
                err.contains("catalog.db file_versions row")
                    && err.contains("\"a.txt\"")
                    && err.contains(needle),
                "{name}: {err}"
            );
        }
    }

    /// #606 C-2: `catalog rebuild` takes each version's file list from the
    /// tape's `catalog.db`; a path the writer never makes is refused, naming
    /// the row, before anything is imported: absolute, a `..` component, a
    /// `/` from `\x2f`, or not the writer's escape of its bytes. Before, the
    /// path was "the catalog's own value", taken as stored.
    #[test]
    fn a_path_the_writer_never_makes_is_refused_naming_the_row() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let dir = tempfile::tempdir().unwrap();
        for (i, (path, says)) in [
            ("/etc/passwd", "is absolute"),
            ("a/../../x", "a `..` component"),
            ("a\\x2fb", "a `/` written as `\\x2f`"),
            ("\\x41bc", "is not the writer's escape"),
        ]
        .into_iter()
        .enumerate()
        {
            let p = dir.path().join(format!("path-{i}.db"));
            write(&conn, &[ss_id], &p).unwrap();
            let out = Connection::open(&p).unwrap();
            out.execute(
                "UPDATE paths SET path = ?1 WHERE path = 'a.txt'",
                rusqlite::params![path],
            )
            .unwrap();
            drop(out);
            let err = read(&p).unwrap_err().to_string();
            assert!(
                err.contains("catalog.db file_versions row")
                    && err.contains(says)
                    && err.contains(&format!("{path:?}")),
                "{path:?}: {err}"
            );
        }
    }

    /// #595 5-C2 (§1.4): SQLite reads any non-zero integer as true, so a
    /// `continues` of 2 was accepted; it is refused naming the row.
    #[test]
    fn a_continues_outside_zero_and_one_is_refused_naming_the_row() {
        let conn = crate::db::open_memory().unwrap();
        let (_unit, ss_id) = insert_unit_snapshot_stageset_slice_file(&conn, "unit-a");
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("continues.db");
        write(&conn, &[ss_id], &p).unwrap();
        let out = Connection::open(&p).unwrap();
        out.execute_batch(
            "PRAGMA ignore_check_constraints = 1; UPDATE stage_slices SET continues = 2;",
        )
        .unwrap();
        drop(out);
        let err = read(&p).unwrap_err().to_string();
        assert!(
            err.contains("stage_slices row") && err.contains("continues is 2"),
            "{err}"
        );
    }

    /// Issue #413: a rebuild streams one version's rows at a time, and each
    /// version is one range of a b-tree, not a scan of every row on the tape
    /// (a rebuild reads one version per unit). Streamed version by version,
    /// the rows are exactly what [`read`] returns, in the same order.
    #[test]
    fn a_version_streams_as_one_range() {
        let conn = crate::db::open_memory().unwrap();
        let ss: Vec<i64> = ["unit-a", "unit-b", "unit-c"]
            .iter()
            .map(|u| insert_unit_snapshot_stageset_slice_file(&conn, u).1)
            .collect();
        for (n, &ss_id) in ss.iter().enumerate() {
            let snap = snapshot_of(&conn, ss_id);
            for i in 0..=n {
                crate::db::files::fixture::insert(
                    &conn,
                    snap,
                    &format!("more/{i}.bin"),
                    i as i64,
                    "regular",
                    None,
                );
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("catalog.db");
        write(&conn, &ss, &out_path).unwrap();
        let whole = read(&out_path).unwrap();
        assert_eq!(whole.files.len(), 3 + 1 + 2 + 3);

        let (ontape, cat) = read_all_but_files(&out_path).unwrap();
        assert!(cat.files.is_empty(), "the files are left to the stream");
        let spans = FileSpans::read(&ontape).unwrap();
        assert_eq!(spans.snapshot_ids().len(), 3, "one span per version");
        let mut streamed = Vec::new();
        for snap in spans.snapshot_ids() {
            spans
                .stream(&ontape, snap, |entries| {
                    for e in entries {
                        streamed.push(FileRow {
                            snapshot_id: snap,
                            entry: e?,
                        });
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(streamed, whole.files);

        let plan: Vec<String> = ontape
            .prepare(&format!("EXPLAIN QUERY PLAN {FILE_VERSIONS_OF_SNAPSHOT}"))
            .unwrap()
            .query_map(rusqlite::params![1, 1, 1], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().all(|d| d.starts_with("SEARCH")),
            "one version must be a range of keys, not a scan of every row: {plan:?}"
        );
    }
}
