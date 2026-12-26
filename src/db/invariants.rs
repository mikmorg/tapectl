//! What must hold of every catalog and no schema rule holds: `db fsck`'s list
//! of contradictions, which `db import` asks of a backup too.
//!
//! **What may stand here.** A finding makes `db fsck` exit 1, and the
//! scheduled backup and the lifecycle suite both take that for a fault. So a
//! rule stands here only when no command of tapectl's makes a state that
//! breaks it, whatever the operator did or in what order. A judgement of the
//! archive (a volume with no copy elsewhere, one with no place recorded) is
//! `audit`'s. Three that read like contradictions and are not, each a state
//! commands do make:
//!
//! - one cartridge's sticker that is another's chip serial: a cartridge
//!   registered under what is another one's serial, which a contact then
//!   learns for that other (`volume::binding::record_medium_serial`);
//! - a sealed volume with no seal date: `catalog rebuild` leaves it out when
//!   the tape's own does not read as a date (#305);
//! - a volume and its cartridge in two places: a volume placed by `volume
//!   move` before it was bound to a cartridge that lay elsewhere (item 220).
//!
//! Each finding is one sentence that names a unit, volume, cartridge, key or
//! location. None is repaired by `db fsck --repair`, which deletes rows
//! whose parent is gone: here every row is whole and one of its values is
//! wrong, and the tool cannot tell what the right one was.

use rusqlite::Connection;

use crate::error::Result;

/// How many rows one rule names; the rest are counted.
const NAMED: usize = 10;

/// The way on after a finding, said once under the list.
pub const WAY_ON: &str = "no tapectl command makes a record like those, and `--repair` does not \
     touch them: put back a backup made before them (`tapectl db import FILE`), or, with no \
     tapectl running and after `tapectl db backup FILE`, correct the row named with `sqlite3`";

/// What [`findings`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    pub findings: Vec<String>,
    /// A check left out, and why.
    pub notes: Vec<String>,
}

/// Read every rule of the catalog on `conn`. Reads only; a catalog behind
/// this build's schema is read as far as its tables go.
pub fn findings(conn: &Connection) -> Result<Read> {
    let mut read = Read::default();
    for rule in rules() {
        let mut stmt = conn.prepare(&rule)?;
        let mut rows = stmt.query([])?;
        let mut found = 0usize;
        while let Some(row) = rows.next()? {
            found += 1;
            if found <= NAMED {
                read.findings.push(row.get(0)?);
            }
        }
        if found > NAMED {
            read.findings.push(format!(
                "and {} more like the one above",
                crate::render::plural((found - NAMED) as i64, "record", "records")
            ));
        }
    }
    match crate::db::marks::contradictions(conn)? {
        Some(found) => read.findings.extend(found),
        None => read.notes.push(
            "pending marks: not checked, this catalog has not finished migrating and has none \
             yet"
            .into(),
        ),
    }
    Ok(read)
}

/// `photos v2`, of the `snapshots` row `s` and its unit `u`.
const VERSION: &str = "(COALESCE(u.name, 'an unknown unit') || ' v' || COALESCE(s.version, '?'))";
/// The stage set `ss` and what it is of.
const STAGE_SET: &str = "('stage set ' || ss.id || ' of ' \
     || COALESCE(u.name, 'an unknown unit') || ' v' || COALESCE(s.version, '?'))";
const OF_STAGE_SET: &str = "LEFT JOIN snapshots s ON s.id = ss.snapshot_id \
     LEFT JOIN units u ON u.id = s.unit_id";

/// The columns that hold a size or a count: `(who, from, columns)`.
fn whole_numbers() -> Vec<(String, String, &'static [&'static str])> {
    vec![
        (
            "'volume ' || v.label".into(),
            "volumes v".into(),
            &[
                "v.capacity_bytes",
                "v.mam_capacity_bytes",
                "v.mam_remaining_at_start",
                "v.bytes_written",
                "v.num_data_files",
                "v.ended_after",
            ],
        ),
        (
            "'cartridge ' || c.barcode".into(),
            "cartridges c".into(),
            &["c.nominal_capacity"],
        ),
        (
            VERSION.into(),
            "snapshots s LEFT JOIN units u ON u.id = s.unit_id".into(),
            &["s.total_size", "s.file_count"],
        ),
        (
            STAGE_SET.into(),
            format!("stage_sets ss {OF_STAGE_SET}"),
            &[
                "ss.slice_size",
                "ss.num_slices",
                "ss.stream_bytes",
                "ss.total_encrypted_size",
            ],
        ),
        (
            format!("'slice row ' || sl.id || ' of ' || COALESCE({STAGE_SET}, 'no stage set')"),
            format!(
                "stage_slices sl LEFT JOIN stage_sets ss ON ss.id = sl.stage_set_id {OF_STAGE_SET}"
            ),
            &["sl.slice_number", "sl.size_bytes", "sl.encrypted_bytes"],
        ),
    ]
}

/// The columns that say yes or no and that no CHECK holds to it.
const YES_OR_NO: [(&str, &str, &str); 7] = [
    (
        "'tenant \"' || t.name || '\"'",
        "tenants t",
        "t.is_operator",
    ),
    (
        "'key \"' || k.alias || '\"'",
        "encryption_keys k",
        "k.is_active",
    ),
    (
        "'key \"' || k.alias || '\"'",
        "encryption_keys k",
        "k.is_escrow",
    ),
    ("'unit ' || u.name", "units u", "u.encrypt"),
    ("'volume ' || v.label", "volumes v", "v.has_manifest"),
    (
        "'the record that volume ' || COALESCE(v.label, '?') || ' holds ' \
         || COALESCE(u.name, 'an unknown unit') || ' v' || COALESCE(s.version, '?')",
        "writes w LEFT JOIN volumes v ON v.id = w.volume_id \
         LEFT JOIN snapshots s ON s.id = w.snapshot_id LEFT JOIN units u ON u.id = s.unit_id",
        "w.write_verified",
    ),
    (
        STAGE_SET,
        "stage_sets ss LEFT JOIN snapshots s ON s.id = ss.snapshot_id \
         LEFT JOIN units u ON u.id = s.unit_id",
        "ss.encrypted",
    ),
];

/// One SELECT for each rule, of one text column: the finding for each row
/// that breaks it. A row whose parent is gone is the foreign-key check's to
/// name, so a join that would miss it is an outer one only where the row's
/// own value is what is judged.
fn rules() -> Vec<String> {
    let mut rules = Vec::new();
    // A REAL here stopped `catalog stats` with a type error, and a negative
    // size is subtracted from every total it is in.
    for (who, from, columns) in whole_numbers() {
        for column in columns {
            let name = column.split('.').next_back().unwrap_or(column);
            rules.push(format!(
                "SELECT {who} || ' has a size or count that is not a whole number, or is \
                        negative: {name} is ' || quote({column})
                   FROM {from}
                  WHERE {column} IS NOT NULL
                    AND (typeof({column}) <> 'integer' OR {column} < 0)"
            ));
        }
    }
    for (who, from, column) in YES_OR_NO {
        let name = column.split('.').next_back().unwrap_or(column);
        rules.push(format!(
            "SELECT {who} || ' has a yes-or-no value that is neither: {name} is ' || quote({column})
               FROM {from}
              WHERE typeof({column}) <> 'integer' OR {column} NOT IN (0, 1)"
        ));
    }
    rules.push(format!(
        "SELECT 'the record that volume ' || v.label || ' holds ' || {VERSION}
                || ' names another version than its staging does (stage set ' || ss.id || ' is of '
                || COALESCE(su.name, 'an unknown unit') || ' v' || COALESCE(ts.version, '?') || ')'
           FROM writes w
           JOIN volumes v ON v.id = w.volume_id
           JOIN snapshots s ON s.id = w.snapshot_id
           LEFT JOIN units u ON u.id = s.unit_id
           JOIN stage_sets ss ON ss.id = w.stage_set_id
           JOIN snapshots ts ON ts.id = ss.snapshot_id
           LEFT JOIN units su ON su.id = ts.unit_id
          WHERE w.snapshot_id <> ss.snapshot_id"
    ));
    rules.push(
        "SELECT 'a deposit of volume ' || v.label || ' is recorded at \"' || l.name
                || '\", which is not a warehouse'
           FROM volume_deposits d
           JOIN volumes v ON v.id = d.volume_id
           JOIN locations l ON l.id = d.location_id
          WHERE l.kind <> 'warehouse'"
            .into(),
    );
    rules.push(
        "SELECT 'cartridge ' || c.barcode || ' is recorded in the warehouse \"' || l.name
                || '\", where no cartridge is'
           FROM cartridges c
           JOIN locations l ON l.id = c.location_id
          WHERE l.kind = 'warehouse'"
            .into(),
    );
    // `position` is a TEXT column: a tape file number, spelled as one.
    rules.push(
        "SELECT 'a tape position of volume ' || COALESCE(v.label, '?')
                || ' is not a whole number: ' || quote(p.position)
           FROM write_positions p
           LEFT JOIN writes w ON w.id = p.write_id
           LEFT JOIN volumes v ON v.id = w.volume_id
          WHERE CAST(CAST(p.position AS INTEGER) AS TEXT) <> p.position
             OR CAST(p.position AS INTEGER) < 0"
            .into(),
    );
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of everything, each row as a command would leave it: `photos` v1
    /// and v2 staged, v1 on the sealed volume V1 on cartridge C1, deposited
    /// at the warehouse.
    fn catalog() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (id, name) VALUES (1, 'acme');
             INSERT INTO encryption_keys (id, tenant_id, alias, fingerprint, public_key)
                 VALUES (1, 1, 'acme-primary', 'f1', 'age1a');
             INSERT INTO locations (id, name, kind) VALUES (1, 'shelf', 'shelf'),
                                                           (2, 'glacier', 'warehouse');
             INSERT INTO units (id, uuid, name, tenant_id) VALUES (1, 'u-1', 'photos', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path, total_size, file_count)
                 VALUES (1, 1, 1, '/p', 10, 1), (2, 1, 2, '/p', 10, 1);
             INSERT INTO stage_sets (id, snapshot_id, slice_size) VALUES (1, 1, 512), (2, 2, 512);
             INSERT INTO stage_slices (id, stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (1, 1, 1, 10, 20, 'a', 'b');
             INSERT INTO cartridges (id, barcode, media_type, nominal_capacity, location_id)
                 VALUES (1, 'C1', 'LTO-6', 2500000000000, 1);
             INSERT INTO volumes (id, label, backend_type, backend_name, capacity_bytes, status,
                                  sealed_at, location_id)
                 VALUES (1, 'V1', 'lto', 'l', 2500000000000, 'sealed', '2026-12-01 10:00:00', 1);
             INSERT INTO cartridge_volumes (cartridge_id, volume_id) VALUES (1, 1);
             INSERT INTO volume_deposits (volume_id, location_id) VALUES (1, 2);
             INSERT INTO writes (id, stage_set_id, snapshot_id, volume_id, status)
                 VALUES (1, 1, 1, 1, 'completed');
             INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                 VALUES (1, 1, '5', 'written');",
        )
        .unwrap();
        conn
    }

    fn found(conn: &Connection) -> Vec<String> {
        let read = findings(conn).unwrap();
        assert!(read.notes.is_empty(), "{:?}", read.notes);
        read.findings
    }

    /// Each contradiction, put in by SQL, is one finding that names what it
    /// is about in the catalog's own words.
    #[test]
    fn each_contradiction_is_named_in_the_catalogs_words() {
        let cases = [
            (
                "UPDATE volumes SET bytes_written = 1.5",
                "volume V1 has a size or count that is not a whole number, or is negative: \
                 bytes_written is 1.5",
            ),
            (
                "UPDATE cartridges SET nominal_capacity = -1",
                "cartridge C1 has a size or count that is not a whole number, or is negative: \
                 nominal_capacity is -1",
            ),
            (
                "UPDATE snapshots SET total_size = 'big' WHERE id = 2",
                "photos v2 has a size or count that is not a whole number, or is negative: \
                 total_size is 'big'",
            ),
            (
                "UPDATE stage_sets SET num_slices = 0.5 WHERE id = 2",
                "stage set 2 of photos v2 has a size or count that is not a whole number, or \
                 is negative: num_slices is 0.5",
            ),
            (
                "UPDATE stage_slices SET encrypted_bytes = -20",
                "slice row 1 of stage set 1 of photos v1 has a size or count that is not a \
                 whole number, or is negative: encrypted_bytes is -20",
            ),
            (
                "UPDATE writes SET snapshot_id = 2",
                "the record that volume V1 holds photos v2 names another version than its \
                 staging does (stage set 1 is of photos v1)",
            ),
            (
                "UPDATE volume_deposits SET location_id = 1",
                "a deposit of volume V1 is recorded at \"shelf\", which is not a warehouse",
            ),
            (
                "UPDATE cartridges SET location_id = 2",
                "cartridge C1 is recorded in the warehouse \"glacier\", where no cartridge is",
            ),
            (
                "UPDATE tenants SET is_operator = 2",
                "tenant \"acme\" has a yes-or-no value that is neither: is_operator is 2",
            ),
            (
                "UPDATE encryption_keys SET is_active = 'yes'",
                "key \"acme-primary\" has a yes-or-no value that is neither: is_active is 'yes'",
            ),
            (
                "UPDATE encryption_keys SET is_escrow = -1",
                "key \"acme-primary\" has a yes-or-no value that is neither: is_escrow is -1",
            ),
            (
                "UPDATE units SET encrypt = 3",
                "unit photos has a yes-or-no value that is neither: encrypt is 3",
            ),
            (
                "UPDATE volumes SET has_manifest = 9",
                "volume V1 has a yes-or-no value that is neither: has_manifest is 9",
            ),
            (
                "UPDATE writes SET write_verified = 2",
                "the record that volume V1 holds photos v1 has a yes-or-no value that is \
                 neither: write_verified is 2",
            ),
            (
                "UPDATE stage_sets SET encrypted = 2 WHERE id = 1",
                "stage set 1 of photos v1 has a yes-or-no value that is neither: encrypted is 2",
            ),
            (
                "UPDATE write_positions SET position = '5a'",
                "a tape position of volume V1 is not a whole number: '5a'",
            ),
            (
                "INSERT INTO pending_marks (kind, volume_id, verdict, raised_by)
                     VALUES ('later_kind', 1, 'x', 'y')",
                "a pending mark of a kind this tapectl does not know ('later_kind') on volume V1",
            ),
            (
                "INSERT INTO pending_marks (kind, volume_id, subject, subject_name, verdict,
                                            raised_by)
                     VALUES ('import_returned', 1, 's1', 'b.db', 'retired', 'db import')",
                "volume V1 is marked as brought back by an import of 'b.db' that is not itself \
                 open",
            ),
        ];
        for (sql, expected) in cases {
            let conn = catalog();
            assert_eq!(found(&conn), Vec::<String>::new(), "the control");
            conn.execute_batch(sql).unwrap();
            assert_eq!(found(&conn), vec![expected.to_string()], "{sql}");
        }
    }

    /// The admission rule: states a command does make, or that are not
    /// recorded, are none of them findings.
    #[test]
    fn what_a_command_can_leave_is_no_finding() {
        for sql in [
            // An older build's rebuild, and every column that may be empty.
            "UPDATE volumes SET sealed_at = NULL, mam_capacity_bytes = NULL, ended_after = NULL",
            "UPDATE snapshots SET total_size = NULL, file_count = NULL",
            // `volume move` before a bind.
            "INSERT INTO locations (id, name) VALUES (3, 'safe');
             UPDATE volumes SET location_id = 3",
            // A sticker that is the serial another cartridge learned.
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity)
                 VALUES ('S9', 'LTO-6', 1);
             UPDATE cartridges SET serial_number = 'S9' WHERE id = 1",
            "INSERT INTO pending_marks (kind, subject, subject_name, verdict, raised_by)
                 VALUES ('import', 's1', 'b.db', 'compared', 'db import');
             INSERT INTO pending_marks (kind, volume_id, subject, subject_name, verdict, raised_by)
                 VALUES ('import_returned', 1, 's1', 'b.db', 'retired', 'db import')",
            // Settled marks wait for nobody.
            "INSERT INTO pending_marks (kind, verdict, raised_by, settled_at, settled_by)
                 VALUES ('later_kind', 'x', 'y', '2026-12-01', 'operator')",
        ] {
            let conn = catalog();
            conn.execute_batch(sql).unwrap();
            assert_eq!(found(&conn), Vec::<String>::new(), "{sql}");
        }
    }

    /// Ten rows of one rule are named, the rest counted.
    #[test]
    fn a_rule_broken_by_many_rows_names_ten() {
        let conn = catalog();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 13)
             INSERT INTO units (uuid, name, tenant_id, encrypt)
                 SELECT 'x' || i, 'unit' || i, 1, 7 FROM n",
        )
        .unwrap();
        let found = found(&conn);
        assert_eq!(found.len(), 11, "{found:?}");
        assert_eq!(found[10], "and 3 records more like the one above");
    }
}
