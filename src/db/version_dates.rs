//! The two dates a catalog may not have: when a version was taken, and when
//! a staging of it was made.
//!
//! A catalog of 2.5.0 records both (`snapshots.taken_at`,
//! `stage_sets.tapectl_version` beside `staged_at`), and a rebuild from a
//! tape that states them restores them. Older rows look dated and may not
//! be: a rebuild writes its own day in `snapshots.created_at` (NOT NULL),
//! and before 2.5.0 wrote it in `stage_sets.staged_at` too. **Every reader
//! that shows or compares one of the two dates takes it from here**, so the
//! day of a rebuild is never shown as the version's.

/// SQL for when the version of the `snapshots` row `s` was taken, or NULL
/// for "not recorded": `taken_at`; else `created_at`, for a version this
/// catalog snapshotted itself (which is when it took it); else NULL. A
/// version is a rebuild's when its first stage set is one: a rebuild inserts
/// the two together, and `snapshot create` makes a row with none.
pub fn taken_at_sql(s: &str) -> String {
    format!(
        "COALESCE({s}.taken_at,
                  CASE WHEN COALESCE((SELECT o.origin FROM stage_sets o
                                       WHERE o.snapshot_id = {s}.id
                                       ORDER BY o.id LIMIT 1), 'staged') <> 'rebuilt'
                       THEN {s}.created_at END)"
    )
}

/// SQL for when the staging of the `stage_sets` row `ss` was made, or NULL
/// for "not recorded" (and for one not staged yet): a rebuilt row's
/// `staged_at` counts only with the `tapectl_version` a tape states beside
/// it.
pub fn staged_at_sql(ss: &str) -> String {
    format!(
        "CASE WHEN {ss}.origin <> 'rebuilt' OR {ss}.tapectl_version IS NOT NULL
              THEN {ss}.staged_at END"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each shape a row can have: this catalog's own, of before 2.5.0 and of
    /// it; a rebuild's, from a tape that says and one that does not; and an
    /// own version a rebuilt staging was later attached to.
    #[test]
    fn a_rebuilds_day_is_never_the_versions() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name) VALUES ('t');
             INSERT INTO units (uuid, name, tenant_id) VALUES ('u', 'u', 1);
             INSERT INTO snapshots (id, unit_id, version, source_path, created_at, taken_at)
             VALUES (1, 1, 1, '/s', '2026-01-01 00:00:00', NULL),
                    (2, 1, 2, '/s', '2026-01-01 00:00:00', '2020-02-02 02:02:02'),
                    (3, 1, 3, '/s', '2026-01-01 00:00:00', NULL),
                    (4, 1, 4, '/s', '2026-01-01 00:00:00', '2020-02-02 02:02:02'),
                    (5, 1, 5, '/s', '2026-01-01 00:00:00', NULL);
             INSERT INTO stage_sets (snapshot_id, status, origin, slice_size, staged_at,
                                     tapectl_version)
             VALUES (3, 'cleaned', 'rebuilt', 1, '2026-01-01 00:00:00', NULL),
                    (4, 'cleaned', 'rebuilt', 1, '2020-02-03 00:00:00', '2.5.0'),
                    (5, 'cleaned', 'staged', 1, '2025-05-05 00:00:00', NULL),
                    (5, 'cleaned', 'rebuilt', 1, '2026-01-01 00:00:00', NULL);",
        )
        .unwrap();
        let all = |sql: String| -> Vec<Option<String>> {
            conn.prepare(&sql)
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let own = Some("2026-01-01 00:00:00".to_string());
        let stated = Some("2020-02-02 02:02:02".to_string());
        assert_eq!(
            all(format!(
                "SELECT {} FROM snapshots s ORDER BY s.id",
                taken_at_sql("s")
            )),
            [own.clone(), stated.clone(), None, stated, own]
        );
        assert_eq!(
            all(format!(
                "SELECT {} FROM stage_sets ss ORDER BY ss.id",
                staged_at_sql("ss")
            )),
            [
                None,
                Some("2020-02-03 00:00:00".into()),
                Some("2025-05-05 00:00:00".into()),
                None
            ]
        );
    }
}
