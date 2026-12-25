//! A tape that holds one version in two stagings, rebuilt. It comes of
//! ordinary commands: a version staged and written to one tape, staged again
//! (`stage create --version`) and written to another, and the two compacted
//! onto a third. Everything is real but the drive, as in the restore
//! fixture; no catalog row is made by hand but where a test damages or takes
//! one away.

use rusqlite::Connection;
use tempfile::TempDir;

use crate::error::Result;
use crate::store::{MemStore, Store, Tier};
use crate::tape::contact::{ContactSite, Medium, Operation};
use crate::volume::rebuild::{self, RebuildReport};
use crate::volume::restore::fixture::{copy_of, files, Home, BS, DEVICE, OPERATOR};
use crate::volume::restore::repair_tests::tests::two_stagings_on;
use crate::volume::{recovery, restore, verify};

const A: &str = "RPR-A";
const B: &str = "RPR-B";
const UNIT: &str = "alpha";
/// The tape both stagings were compacted onto.
const BOTH: &str = "TWO-C";

fn site(h: &Home, operation: Operation) -> ContactSite<'_> {
    ContactSite::new(&h.config, operation, DEVICE, Medium::NoBackend)
}

/// The home after both stagings were read back from their tapes, with the
/// two set ids. The next write lists them in the order of the labels they
/// came from; `turned`, the later staging is on the first, so it lists that
/// one first.
fn read_back(turned: bool) -> (Home, i64, i64) {
    let (a, b) = if turned { (B, A) } else { (A, B) };
    let (mut h, one, two) = two_stagings_on(&files("alpha", 12, 60_000, 1), a, b);
    for label in [A, B] {
        let mut store = copy_of(&h.tapes[label]);
        recovery::compact_read(
            &h.conn,
            &h.config,
            label,
            &mut store,
            site(&h, Operation::VolumeCompactRead),
        )
        .unwrap_or_else(|e| panic!("compact-read {label}: {e}"));
    }
    h.volume(BOTH);
    (h, one, two)
}

/// [`read_back`], written to [`BOTH`] and both sources retired.
fn compacted(turned: bool) -> (Home, i64, i64) {
    let (mut h, one, two) = read_back(turned);
    h.write(BOTH);
    for label in [A, B] {
        recovery::compact_finish(&h.conn, &h.config, label, true)
            .unwrap_or_else(|e| panic!("compact-finish {label}: {e}"));
    }
    (h, one, two)
}

fn rebuild_into(conn: &Connection, h: &Home, label: &str) -> Result<RebuildReport> {
    let ids = crate::crypto::keys::load_tenant_identities(&h.conn, &h.paths.keys_dir, OPERATOR)
        .unwrap()
        .identities;
    let scratch = TempDir::new().unwrap();
    rebuild::rebuild_from_store(
        conn,
        &mut copy_of(&h.tapes[label]),
        &ids,
        Some(label),
        "recovered",
        Some("lto6"),
        scratch.path(),
        "memstore",
        site(h, Operation::CatalogRebuild),
    )
}

/// Every write and position of `label` with its slice's ciphertext, in tape
/// order: `(position, sha256_encrypted, writes.status, position status)`.
fn on_tape(conn: &Connection, label: &str) -> Vec<(i64, String, String, String)> {
    conn.prepare(
        "SELECT CAST(wp.position AS INTEGER), sl.sha256_encrypted, w.status, wp.status
           FROM write_positions wp
           JOIN writes w ON w.id = wp.write_id
           JOIN volumes v ON v.id = w.volume_id
           JOIN stage_slices sl ON sl.id = wp.stage_slice_id AND sl.stage_set_id = w.stage_set_id
          WHERE v.label = ?1 ORDER BY 1",
    )
    .unwrap()
    .query_map([label], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn copies(conn: &Connection) -> i64 {
    let sql = format!(
        "SELECT {}",
        crate::policy::coverage::copy_count_expr(
            &crate::policy::coverage::CoverageQuery::current_unit("(SELECT id FROM units)")
        )
    );
    count(conn, &sql)
}

/// What a rebuild of [`BOTH`] must leave in `conn`: both stagings, each with
/// its own slices, writes and tables, one copy of the version, no mark; and
/// every reader of the rows reads the tape by them.
fn assert_both(what: &str, h: &Home, conn: &Connection) {
    let slices = count(&h.conn, "SELECT COUNT(*) FROM stage_slices");
    assert!(slices >= 6, "positive control: {slices} slices");
    assert_eq!(on_tape(conn, BOTH), on_tape(&h.conn, BOTH), "{what}");
    assert_eq!(on_tape(conn, BOTH).len() as i64, slices, "{what}");
    for (sql, n) in [
        ("SELECT COUNT(*) FROM snapshots", 1),
        ("SELECT COUNT(*) FROM stage_sets", 2),
        ("SELECT COUNT(*) FROM stage_slices", slices),
        ("SELECT COUNT(DISTINCT stage_set_id) FROM stage_files", 2),
        (
            "SELECT COUNT(*) FROM writes w JOIN volumes v ON v.id = w.volume_id
              WHERE v.label = 'TWO-C' AND w.status = 'completed'",
            2,
        ),
        ("SELECT COUNT(*) FROM pending_marks", 0),
    ] {
        assert_eq!(count(conn, sql), n, "{what}: {sql}");
    }
    assert_eq!(
        copies(conn),
        1,
        "{what}: two stagings on one tape are one copy"
    );

    let mut store = copy_of(&h.tapes[BOTH]);
    let id = crate::db::queries::volume_id(conn, BOTH).unwrap().unwrap();
    let report = verify::volume_verify_with_store(
        conn,
        &mut store,
        BOTH,
        id,
        BS,
        Tier::Integrity,
        site(h, Operation::VolumeVerify),
    )
    .unwrap_or_else(|e| panic!("{what}: verify: {e}"));
    assert!(
        report.checked as i64 >= slices && report.failed == 0 && report.quarantine.is_none(),
        "{what}: {report:?}"
    );

    let picked = restore::select_write_positions(conn, UNIT, BOTH, None).unwrap();
    let set = picked.stage_set_id;
    let of_the_set = count(
        conn,
        &format!("SELECT COUNT(*) FROM stage_slices WHERE stage_set_id = {set}"),
    );
    assert_eq!(picked.positions.len() as i64, of_the_set, "{what}: one set");
    for p in &picked.positions {
        assert_eq!(p.stage_set_id, set, "{what}");
        let mut bytes = Vec::new();
        store
            .read_file(p.position.parse().unwrap(), &mut bytes)
            .unwrap();
        bytes.truncate(p.encrypted_bytes as usize);
        assert_eq!(
            hex(&bytes),
            p.sha256_encrypted,
            "{what}: slice {}",
            p.slice_number
        );
    }
}

/// The tape rebuilds into an empty catalog and into the one that wrote it,
/// once and again, whichever staging it lists first.
#[test]
fn a_tape_with_two_stagings_of_one_version_rebuilds() {
    for turned in [false, true] {
        let (h, one, two) = compacted(turned);
        let first: i64 = count(
            &h.conn,
            "SELECT w.stage_set_id FROM writes w JOIN volumes v ON v.id = w.volume_id
              JOIN write_positions wp ON wp.write_id = w.id
             WHERE v.label = 'TWO-C' ORDER BY CAST(wp.position AS INTEGER) LIMIT 1",
        );
        assert_eq!(
            first,
            if turned { two } else { one },
            "the order on the tape"
        );

        let same = rebuild_into(&h.conn, &h, BOTH)
            .unwrap_or_else(|e| panic!("turned {turned}: the same home: {e}"));
        assert!(same.is_noop(), "turned {turned}: {same:?}");
        assert_both("the same home", &h, &h.conn);

        let dir = TempDir::new().unwrap();
        let fresh = crate::db::open(&dir.path().join("fresh.db")).unwrap();
        let report = rebuild_into(&fresh, &h, BOTH)
            .unwrap_or_else(|e| panic!("turned {turned}: a new home: {e}"));
        assert_eq!((report.stage_sets, report.writes), (2, 2), "{report:?}");
        assert!(report.version_conflicts.is_empty(), "{report:?}");
        assert_both("a new home", &h, &fresh);
        let again = rebuild_into(&fresh, &h, BOTH).unwrap();
        assert!(again.is_noop(), "turned {turned}: {again:?}");
        assert_both("a new home, again", &h, &fresh);

        // And the tape is compacted in its turn from the rebuilt rows.
        let read = recovery::compact_read(
            &fresh,
            &h.config,
            BOTH,
            &mut copy_of(&h.tapes[BOTH]),
            site(&h, Operation::VolumeCompactRead),
        )
        .unwrap_or_else(|e| panic!("turned {turned}: compact-read: {e}"));
        assert_eq!(read.slices_read, on_tape(&fresh, BOTH).len() as i64);
        // The one restore reads whole, from the home that has the keys.
        let mut bay = h.bay(BOTH, &[]);
        let (r, dest) = h.restore(
            UNIT,
            restore::fixture::What::Unit,
            BOTH,
            &restore::RestoreOptions::default(),
            &mut bay,
        );
        r.unwrap_or_else(|e| panic!("turned {turned}: restore: {e}"));
        restore::fixture::assert_restored(&h, UNIT, dest.path(), &[]);
    }
}

/// A new catalog rebuilt from [`BOTH`], and the volume's label.
pub(crate) fn rebuilt() -> (Connection, TempDir, &'static str) {
    let (h, ..) = compacted(false);
    let dir = TempDir::new().unwrap();
    let fresh = crate::db::open(&dir.path().join("fresh.db")).unwrap();
    rebuild_into(&fresh, &h, BOTH).unwrap();
    (fresh, dir, BOTH)
}

/// The tape is compacted in its turn: both stagings come off it into one
/// directory, each slice its own file with its own bytes, and go onto the
/// next tape as they were; and that tape rebuilds.
#[test]
fn a_tape_with_two_stagings_of_one_version_is_compacted_onward() {
    let (mut h, ..) = compacted(false);
    recovery::compact_read(
        &h.conn,
        &h.config,
        BOTH,
        &mut copy_of(&h.tapes[BOTH]),
        site(&h, Operation::VolumeCompactRead),
    )
    .unwrap();
    let staged: Vec<(String, String)> = h
        .conn
        .prepare("SELECT staging_path, sha256_encrypted FROM stage_slices")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let paths: std::collections::BTreeSet<&String> = staged.iter().map(|(p, _)| p).collect();
    assert_eq!(paths.len(), staged.len(), "a file for each slice");
    assert!(staged.len() >= 6, "{staged:?}");
    for (path, sha256) in &staged {
        assert_eq!(&hex(&std::fs::read(path).unwrap()), sha256, "{path}");
    }

    let slices = |conn: &Connection, label: &str| -> Vec<String> {
        on_tape(conn, label).into_iter().map(|row| row.1).collect()
    };
    h.volume("TWO-E");
    h.write("TWO-E");
    recovery::compact_finish(&h.conn, &h.config, BOTH, true).unwrap();
    assert_eq!(slices(&h.conn, "TWO-E"), slices(&h.conn, BOTH));
    assert_eq!(copies(&h.conn), 1);

    let dir = TempDir::new().unwrap();
    let fresh = crate::db::open(&dir.path().join("fresh.db")).unwrap();
    rebuild_into(&fresh, &h, "TWO-E").unwrap();
    assert_eq!(on_tape(&fresh, "TWO-E"), on_tape(&h.conn, "TWO-E"));
}

/// A stage set whose rows disagree with the tape is refused still, with the
/// other staging of its version beside it: one slice or every slice, of the
/// block listed first or second.
#[test]
fn a_staging_that_disagrees_is_refused_beside_a_sound_one() {
    let (h, one, two) = compacted(false);
    let before = on_tape(&h.conn, BOTH);
    for set in [one, two] {
        for slices in ["slice_number = 1", "slice_number = 2", "1"] {
            h.conn
                .execute_batch(&format!(
                    "CREATE TEMP TABLE kept AS SELECT id, sha256_encrypted AS sha FROM stage_slices;
                     UPDATE stage_slices SET sha256_encrypted = 'feedface' || slice_number
                      WHERE stage_set_id = {set} AND {slices}"
                ))
                .unwrap();
            let refused = rebuild_into(&h.conn, &h, BOTH)
                .expect_err("a stage set that disagrees")
                .to_string();
            assert!(
                refused.contains(&format!("of stage set {set}: the catalog records"))
                    && refused.contains("feedface")
                    && refused.contains("rolled back"),
                "set {set}, {slices}: {refused}"
            );
            h.conn
                .execute_batch(
                    "UPDATE stage_slices SET sha256_encrypted =
                        (SELECT sha FROM kept WHERE kept.id = stage_slices.id);
                     DROP TABLE kept",
                )
                .unwrap();
            assert_eq!(on_tape(&h.conn, BOTH), before);
            assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM stage_sets"), 2);
        }
    }
    assert!(rebuild_into(&h.conn, &h, BOTH).unwrap().is_noop());
}

/// One staging whole and the other cut by the tape's early warning, which the
/// next tape then holds whole: rebuilt in either order, the rows are the writing
/// catalog's, and a restore from the tape takes the whole one.
#[test]
fn a_whole_staging_beside_a_range_of_another_rebuilds() {
    // Where the second block's second slice lies, from a run with no warning.
    let (h, one, _) = compacted(false);
    let whole = count(
        &h.conn,
        &format!("SELECT COUNT(*) FROM stage_slices WHERE stage_set_id = {one}"),
    ) as usize;
    let positions = on_tape(&h.conn, BOTH);
    let second = positions[whole + 1].0 as usize;
    let stored = |n: usize| -> u64 {
        h.tapes[BOTH].files[..n]
            .iter()
            .map(|f| f.len().next_multiple_of(BS) as u64)
            .sum()
    };
    let at = (stored(second) + stored(second + 1)) / 2;

    let (mut h, ..) = read_back(false);
    let blank = h.tapes.remove(BOTH).unwrap();
    let mut armed = MemStore::new(BS).with_early_warning_after(at);
    armed.files = blank.files;
    armed.syncs = blank.syncs;
    h.tapes.insert(BOTH.to_string(), armed);
    h.write(BOTH);
    h.volume("TWO-D");
    h.write("TWO-D");
    let statuses = |conn: &Connection| -> Vec<(String, String)> {
        conn.prepare(
            "SELECT v.label, w.status FROM writes w JOIN volumes v ON v.id = w.volume_id
              WHERE v.label LIKE 'TWO-%' ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let said = |label: &str, status: &str| (label.to_string(), status.to_string());
    assert_eq!(
        statuses(&h.conn),
        [
            said(BOTH, "completed"),
            said(BOTH, "range"),
            said("TWO-D", "completed")
        ],
        "the shape this test is of"
    );
    for order in [[BOTH, "TWO-D"], ["TWO-D", BOTH]] {
        let dir = TempDir::new().unwrap();
        let fresh = crate::db::open(&dir.path().join("fresh.db")).unwrap();
        for label in order {
            rebuild_into(&fresh, &h, label).unwrap_or_else(|e| panic!("{order:?}: {label}: {e}"));
        }
        for label in order {
            assert_eq!(on_tape(&fresh, label), on_tape(&h.conn, label), "{order:?}");
            assert!(rebuild_into(&fresh, &h, label).unwrap().is_noop());
        }
        assert_eq!(statuses(&fresh), statuses(&h.conn), "{order:?}");
        assert_eq!(count(&fresh, "SELECT COUNT(*) FROM stage_sets"), 2);
        let picked = restore::select_write_positions(&fresh, UNIT, BOTH, None).unwrap();
        assert_eq!(picked.positions.len(), whole, "{order:?}: the whole one");
    }
}

/// `snapshot purge` takes a version's file list, by design. A rebuild of a
/// sound tape of it is no conflict, puts no file row back and leaves the
/// version purged: where the catalog has the tape's staging, and where it has
/// not, which it then records as it does any other's.
#[test]
fn a_tape_of_a_purged_version_is_no_conflict_and_brings_no_list_back() {
    for staging_known in [true, false] {
        let mut h = Home::new("256K", None, 1);
        h.unit(
            super::restore::fixture::TENANT,
            UNIT,
            &files("alpha", 12, 60_000, 1),
        );
        h.stage(UNIT);
        h.volume(BOTH);
        h.write(BOTH);
        let tape = on_tape(&h.conn, BOTH);
        h.conn
            .execute("UPDATE snapshots SET status = 'reclaimable'", [])
            .unwrap();
        crate::cli::snapshot::snapshot_purge(&h.conn, UNIT, 1, false).unwrap();
        let listed = "SELECT COUNT(*) FROM file_versions";
        assert_eq!(count(&h.conn, listed), 0, "purged");
        if !staging_known {
            h.conn
                .execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     DELETE FROM write_positions; DELETE FROM writes;
                     DELETE FROM stage_slices; DELETE FROM stage_files; DELETE FROM stage_ids;
                     DELETE FROM stage_sets;
                     PRAGMA foreign_keys = ON;",
                )
                .unwrap();
        }
        let check = |report: &RebuildReport| {
            assert!(
                report.version_conflicts.is_empty(),
                "{staging_known}: {report:?}"
            );
            assert_eq!(report.files, 0, "{staging_known}");
            assert_eq!(count(&h.conn, listed), 0, "{staging_known}");
            assert_eq!(count(&h.conn, "SELECT COUNT(*) FROM pending_marks"), 0);
            assert_eq!(on_tape(&h.conn, BOTH), tape, "{staging_known}: the copy");
            let purged = "SELECT COUNT(*) FROM snapshots WHERE status = 'purged'";
            assert_eq!(count(&h.conn, purged), 1, "{staging_known}");
        };
        check(&rebuild_into(&h.conn, &h, BOTH).unwrap());
        let again = rebuild_into(&h.conn, &h, BOTH).unwrap();
        check(&again);
        assert!(again.is_noop(), "{staging_known}: {again:?}");

        // The figures apart: a count is other content; a size alone cannot
        // be told, and with the tape's staging known that is no mark.
        for (figures, verdict) in [
            (
                "file_count = file_count + 1",
                if staging_known { "merged" } else { "differ" },
            ),
            (
                "file_count = file_count - 1, total_size = total_size + 1",
                if staging_known { "" } else { "unknown" },
            ),
        ] {
            h.conn
                .execute(&format!("UPDATE snapshots SET {figures}"), [])
                .unwrap();
            if !staging_known {
                h.conn
                    .execute_batch(
                        "PRAGMA foreign_keys = OFF;
                         DELETE FROM write_positions; DELETE FROM writes;
                         DELETE FROM stage_slices; DELETE FROM stage_files; DELETE FROM stage_ids;
                         DELETE FROM stage_sets;
                         PRAGMA foreign_keys = ON;",
                    )
                    .unwrap();
            }
            let report = rebuild_into(&h.conn, &h, BOTH).unwrap();
            let said: Vec<&str> = report
                .version_conflicts
                .iter()
                .map(|c| c.verdict.as_str())
                .collect();
            let expected: Vec<&str> = Some(verdict)
                .filter(|v| !v.is_empty())
                .into_iter()
                .collect();
            assert_eq!(said, expected, "{staging_known}: {figures}: {report:?}");
            assert_eq!(count(&h.conn, listed), 0, "{staging_known}: {figures}");
        }
    }
}
