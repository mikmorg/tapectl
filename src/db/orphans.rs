//! The rows whose parent row is gone, as `db fsck --repair` deletes them and
//! as it tells the operator what it would delete: in the catalog's words
//! where enough of the row is left to say them.
//!
//! The list of tables and keys is SQLite's own (`pragma_foreign_key_check`),
//! never kept here: the words below cover the tables an operator knows by
//! name, and a table they miss is named as it is.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::policy::coverage;

/// One line of `pragma_foreign_key_check`: a row of `table` that names a
/// `parent` row that is not there. `rowid` is `None` for a WITHOUT ROWID
/// table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub table: String,
    pub rowid: Option<i64>,
    pub parent: String,
    pub fkid: i64,
}

/// Every one of them now, a row once for each key of it that dangles.
pub fn violations(conn: &Connection) -> Result<Vec<Violation>> {
    let mut stmt =
        conn.prepare("SELECT \"table\", rowid, parent, fkid FROM pragma_foreign_key_check")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Violation {
                table: r.get(0)?,
                rowid: r.get(1)?,
                parent: r.get(2)?,
                fkid: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// How many rows each table has, the search index's own tables aside: what a
/// repair deleted beyond the rows it named, by a cascade or in a later pass,
/// is the difference.
pub fn tally(conn: &Connection) -> Result<BTreeMap<String, i64>> {
    let tables: Vec<String> = conn
        .prepare(
            r"SELECT name FROM sqlite_master
              WHERE type = 'table' AND name NOT LIKE 'sqlite\_%' ESCAPE '\'
                AND name NOT LIKE 'paths\_fts%' ESCAPE '\'
              ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut counts = BTreeMap::new();
    for table in tables {
        let n = conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| {
            r.get(0)
        })?;
        counts.insert(table, n);
    }
    Ok(counts)
}

/// `n` rows of `table` in words.
fn rows_of(table: &str, n: i64) -> String {
    let (one, many) = match table {
        "file_versions" => ("file record", "file records"),
        "paths" => ("path", "paths"),
        "stage_files" => ("file-table record", "file-table records"),
        "stage_ids" => ("id-map record", "id-map records"),
        "stage_sets" => ("staging", "stagings"),
        "stage_slices" => ("slice record", "slice records"),
        "write_positions" => ("tape position", "tape positions"),
        "writes" => ("write record", "write records"),
        "cartridge_volumes" => ("cartridge binding", "cartridge bindings"),
        "volume_deposits" => ("warehouse deposit", "warehouse deposits"),
        "snapshots" => ("version", "versions"),
        "units" => ("unit", "units"),
        "volumes" => ("volume", "volumes"),
        _ => return format!("{n} {table} {}", if n == 1 { "row" } else { "rows" }),
    };
    crate::render::plural(n, one, many)
}

/// What a missing row of `parent` was to the row that names it.
fn role(parent: &str) -> &str {
    match parent {
        "archive_sets" => "archive set",
        "cartridges" => "cartridge",
        "locations" => "location",
        "paths" => "path",
        "snapshots" => "version",
        "stage_sets" => "staging",
        "stage_slices" => "slice",
        "tenants" => "tenant",
        "units" => "unit",
        "verification_sessions" => "verify session",
        "volumes" => "volume",
        "writes" => "write",
        other => other,
    }
}

fn gone(whose: &str, parents: &[&str]) -> String {
    let roles: Vec<String> = parents
        .iter()
        .map(|p| format!("{whose} {}'s row", role(p)))
        .collect();
    format!(
        "{} {} gone",
        roles.join(" and "),
        if roles.len() == 1 { "is" } else { "are" }
    )
}

/// The one row `rowid` of `table` in the catalog's words, or `None` when the
/// table is not one an operator knows, or when what would name it is gone.
fn in_words(conn: &Connection, table: &str, rowid: i64) -> Result<Option<String>> {
    let sql = match table {
        "writes" => format!(
            "SELECT CASE WHEN {holds} THEN 'the record that volume ' || v.label || ' holds '
                         ELSE 'the record of a write (' || w.status || ') to volume ' || v.label
                              || ' of ' END || u.name || ' v' || s.version
               FROM writes w JOIN volumes v ON v.id = w.volume_id
               JOIN snapshots s ON s.id = w.snapshot_id JOIN units u ON u.id = s.unit_id
              WHERE w.id = ?1",
            holds = coverage::holds_slices("w")
        ),
        "volume_deposits" => "SELECT 'the record that volume ' || v.label || ' is deposited at \"'
                    || l.name || '\"'
               FROM volume_deposits d JOIN volumes v ON v.id = d.volume_id
               JOIN locations l ON l.id = d.location_id WHERE d.id = ?1"
            .into(),
        "cartridge_volumes" => "SELECT CASE WHEN v.label IS NOT NULL
                         THEN 'the record of volume ' || v.label || '''s cartridge'
                         ELSE 'the record of a volume on cartridge ' || c.barcode END
               FROM cartridge_volumes cv LEFT JOIN volumes v ON v.id = cv.volume_id
               LEFT JOIN cartridges c ON c.id = cv.cartridge_id WHERE cv.id = ?1"
            .into(),
        "volumes" => "SELECT 'volume ' || label || ' itself' FROM volumes WHERE id = ?1".into(),
        "cartridges" => {
            "SELECT 'cartridge ' || barcode || ' itself' FROM cartridges WHERE id = ?1".into()
        }
        "units" => "SELECT 'unit ' || name || ' itself' FROM units WHERE id = ?1".into(),
        "encryption_keys" => {
            "SELECT 'key \"' || alias || '\" itself' FROM encryption_keys WHERE id = ?1".into()
        }
        "snapshots" => "SELECT u.name || ' v' || s.version || ' itself'
               FROM snapshots s JOIN units u ON u.id = s.unit_id WHERE s.id = ?1"
            .into(),
        "stage_sets" => "SELECT 'stage set ' || ss.id || COALESCE(' of ' || u.name || ' v'
                    || s.version, '')
               FROM stage_sets ss LEFT JOIN snapshots s ON s.id = ss.snapshot_id
               LEFT JOIN units u ON u.id = s.unit_id WHERE ss.id = ?1"
            .into(),
        _ => return Ok(None),
    };
    Ok(conn
        .query_row(&sql, params![rowid], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// The volume a `write_positions` row is of, by label.
fn volume_of_position(conn: &Connection, rowid: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT v.label FROM write_positions p JOIN writes w ON w.id = p.write_id
               JOIN volumes v ON v.id = w.volume_id WHERE p.id = ?1",
            params![rowid],
            |r| r.get(0),
        )
        .optional()?)
}

/// The value row `rowid` of `table` has for its key `fkid`: the id of the
/// parent that is not there.
fn missing_id(conn: &Connection, v: &Violation, rowid: i64) -> Result<Option<String>> {
    let column: Option<String> = conn
        .query_row(
            "SELECT \"from\" FROM pragma_foreign_key_list(?1) WHERE id = ?2 ORDER BY seq LIMIT 1",
            params![v.table, v.fkid],
            |r| r.get(0),
        )
        .optional()?;
    let Some(column) = column else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            &format!(
                "SELECT CAST(\"{column}\" AS TEXT) FROM \"{}\" WHERE rowid = ?1",
                v.table
            ),
            params![rowid],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Each row `found` names, once, in words, before anything is deleted: one
/// line for a row an operator knows by name, and one line for each kind and
/// missing parent of the rest.
pub fn describe(conn: &Connection, found: &[Violation]) -> Result<Vec<String>> {
    // A row that names two parents that are gone is one row.
    let mut rows: Vec<(&Violation, i64, Vec<&str>)> = Vec::new();
    let mut at: BTreeMap<(&str, i64), usize> = BTreeMap::new();
    let mut groups: BTreeMap<String, i64> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut count = |key: String, groups: &mut BTreeMap<String, i64>| {
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        *groups.entry(key).or_default() += 1;
    };
    for v in found {
        match v.rowid {
            Some(rowid) => {
                let i = *at.entry((&v.table, rowid)).or_insert_with(|| {
                    rows.push((v, rowid, Vec::new()));
                    rows.len() - 1
                });
                if !rows[i].2.contains(&v.parent.as_str()) {
                    rows[i].2.push(&v.parent);
                }
            }
            None => count(
                format!("{}\u{0}\u{0}{}", v.table, gone("whose", &[&v.parent])),
                &mut groups,
            ),
        }
    }
    let mut lines = Vec::new();
    for (v, rowid, parents) in &rows {
        if let Some(words) = in_words(conn, &v.table, *rowid)? {
            lines.push(format!("{words} ({})", gone("its", parents)));
            continue;
        }
        match v.table.as_str() {
            // One a slice: named by the volume, and counted.
            "write_positions" => {
                let of = volume_of_position(conn, *rowid)?
                    .map(|label| format!(" of volume {label}"))
                    .unwrap_or_default();
                count(
                    format!("{}\u{0}{of}\u{0}{}", v.table, gone("whose", parents)),
                    &mut groups,
                );
            }
            "stage_slices" | "paths" => count(
                format!("{}\u{0}\u{0}{}", v.table, gone("whose", parents)),
                &mut groups,
            ),
            _ => lines.push(format!(
                "{} row {rowid}, whose {} row {} is missing",
                v.table,
                v.parent,
                missing_id(conn, v, *rowid)?.unwrap_or_else(|| "?".into())
            )),
        }
    }
    for key in order {
        let mut parts = key.split('\u{0}');
        let (table, of, why) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        lines.push(format!("{}{of}, {why}", rows_of(table, groups[&key])));
    }
    Ok(lines)
}

/// The line for the rows that go with the ones named: `beyond` counts them by
/// table. `None` when there are none.
pub fn hanging(beyond: &BTreeMap<String, i64>) -> Option<String> {
    let total: i64 = beyond.values().sum();
    if total == 0 {
        return None;
    }
    let each: Vec<String> = beyond
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(table, n)| rows_of(table, *n))
        .collect();
    Some(format!(
        "and {} that {} from these: {}",
        crate::render::plural(total, "row", "rows"),
        if total == 1 { "hangs" } else { "hang" },
        each.join(", ")
    ))
}

/// The volumes in the catalog that are not given up, by id.
pub fn volumes_kept(conn: &Connection) -> Result<BTreeMap<i64, String>> {
    let rows = conn
        .prepare(&format!(
            "SELECT v.id, v.label FROM volumes v WHERE NOT {}",
            coverage::given_up("v")
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The volume whose record of what it holds goes with the row `rowid` of
/// `table`: a write that reached its tape, or a position of one.
pub fn volume_losing(conn: &Connection, table: &str, rowid: i64) -> Result<Option<i64>> {
    let from = match table {
        "writes" => "writes w WHERE w.id = ?1",
        "write_positions" => "write_positions p JOIN writes w ON w.id = p.write_id WHERE p.id = ?1",
        _ => return Ok(None),
    };
    Ok(conn
        .query_row(
            &format!(
                "SELECT w.volume_id FROM {from} AND {}",
                coverage::holds_slices("w")
            ),
            params![rowid],
            |r| r.get(0),
        )
        .optional()?)
}

/// What puts back what a repair deleted, for each volume that lost some of
/// its record (`losing`) or its own row (in `before`, not in `after`).
pub fn way_back(
    before: &BTreeMap<i64, String>,
    after: &BTreeMap<i64, String>,
    losing: &BTreeSet<i64>,
) -> Vec<String> {
    before
        .iter()
        .filter_map(|(id, label)| {
            let what = match (after.contains_key(id), losing.contains(id)) {
                (false, _) => "is no longer in the catalog",
                (true, true) => "lost records",
                (true, false) => return None,
            };
            Some(format!(
                "volume {label} {what}: `tapectl catalog rebuild --from-volume --device <DEVICE> \
                 --key <KEY>` puts back what its tape holds"
            ))
        })
        .collect()
}
