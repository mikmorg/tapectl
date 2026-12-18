//! Advisory scan for dotfiles that still shadow archive_set policy fields.
//!
//! Ratified fix for issue #92 ("Recast of v4.0 §2.2" in
//! `docs/design-errata.md`): newly-written dotfiles omit `[policy]`
//! `checksum_mode`/`compression` unless the operator sets them explicitly,
//! so those fields defer to archive_set/defaults. Pre-existing dotfiles
//! written before this fix (or hand-edited since) may still carry concrete
//! values that shadow their archive set — those are left alone (the
//! operator owns the file) but `config check` should flag them.

use std::path::PathBuf;

use rusqlite::Connection;

use crate::unit::dotfile;

/// A unit whose on-disk dotfile still sets one or both `[policy]` fields,
/// shadowing its archive_set (if any).
#[derive(Debug, Clone)]
pub struct ShadowingDotfile {
    pub unit_name: String,
    pub dotfile_path: PathBuf,
    pub checksum_mode_set: bool,
    pub compression_set: bool,
}

/// A unit whose dotfile could not be READ at all — malformed TOML, or
/// (since issue #211) a `[policy]` key `PolicySection` does not declare.
///
/// Separate from [`ShadowingDotfile`] because it is a different statement:
/// that one says "this file sets something it need not"; this one says
/// "this file cannot be understood, so every command that resolves policy
/// for this unit will fail."
///
/// This exists because #211 changed what "unreadable" means. Before it, an
/// unrecognised `[policy]` key was silently ignored, so skipping such a
/// file cost nothing. After it, that file is a hard `PolicyUnresolvable`
/// for `audit`, `stage create` and `unit info` — while `config check`,
/// the one command an operator runs precisely to find bad configuration,
/// went on saying nothing. Being loud everywhere except the place people
/// look is worse than being quiet everywhere (issue #211's residual).
#[derive(Debug, Clone)]
pub struct UnreadableDotfile {
    pub unit_name: String,
    pub dotfile_path: PathBuf,
    pub reason: String,
}

/// Scan for dotfiles that cannot be read. Advisory, like every other scan
/// here: `config check` reports these and does NOT change its exit code —
/// the commands that actually resolve policy already refuse.
pub fn scan_unreadable(conn: &Connection) -> Vec<UnreadableDotfile> {
    let mut out = Vec::new();
    let Ok(mut stmt) =
        conn.prepare("SELECT name, current_path FROM units WHERE current_path IS NOT NULL")
    else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return out;
    };
    for (unit_name, current_path) in rows.flatten() {
        let dotfile_path = std::path::Path::new(&current_path).join(".tapectl-unit.toml");
        match dotfile_path.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            // Not "no dotfile" (item 358, Q89): report it as unreadable.
            Err(e) => {
                out.push(UnreadableDotfile {
                    unit_name,
                    dotfile_path,
                    reason: format!("cannot look for it ({e})"),
                });
                continue;
            }
        }
        if let Err(e) = dotfile::read_dotfile(&dotfile_path) {
            out.push(UnreadableDotfile {
                unit_name,
                dotfile_path,
                reason: e.to_string(),
            });
        }
    }
    out
}

/// Scan every unit with a known `current_path` for a `.tapectl-unit.toml`
/// whose `[policy]` table sets `checksum_mode` and/or `compression`.
/// Unreadable or malformed dotfiles are skipped here — [`scan_unreadable`]
/// reports those — and this stays advisory, like the policy audit, never a
/// hard error.
pub fn scan(conn: &Connection) -> Vec<ShadowingDotfile> {
    let mut out = Vec::new();

    let mut stmt =
        match conn.prepare("SELECT name, current_path FROM units WHERE current_path IS NOT NULL") {
            Ok(s) => s,
            Err(_) => return out,
        };

    let rows = match stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(r) => r,
        Err(_) => return out,
    };

    for row in rows.flatten() {
        let (unit_name, current_path) = row;
        let dotfile_path = std::path::Path::new(&current_path).join(".tapectl-unit.toml");
        // An error looking is reported by `scan_unreadable`; nothing to read here.
        if !dotfile_path.try_exists().unwrap_or(false) {
            continue;
        }
        let Ok(df) = dotfile::read_dotfile(&dotfile_path) else {
            continue;
        };
        let checksum_mode_set = df.checksum_mode.is_some();
        let compression_set = df.compression.is_some();
        if checksum_mode_set || compression_set {
            out.push(ShadowingDotfile {
                unit_name,
                dotfile_path,
                checksum_mode_set,
                compression_set,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    /// Issue #211's residual: `config check` must not be the one place that
    /// stays quiet about a dotfile every other command now refuses.
    #[test]
    fn scan_unreadable_reports_a_dotfile_with_an_unrecognised_policy_key() {
        let conn = crate::db::open_memory().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".tapectl-unit.toml"),
            // Issue #263: `uuid`/`name`/`tenant` must live under `[unit]`,
            // not bare at the top level — before `DotfileToml` carried its
            // own `#[serde(deny_unknown_fields)]`, those stray top-level
            // keys were silently ignored and this fixture reached the
            // `[policy]` table's own `min_copiez` error anyway; now they
            // would be caught first (correctly) as an unrecognized
            // top-level shape, which is not what this test is about.
            "[unit]\nuuid = \"u1\"\nname = \"photos\"\n\
             created = \"2026-01-01T00:00:00Z\"\ntenant = \"alice\"\n\n\
             [policy]\nmin_copiez = 2\n",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status, current_path)
             VALUES ('u1', 'photos', 1, 'mtime_size', 1, 'active', ?1)",
            rusqlite::params![tmp.path().to_str().unwrap()],
        )
        .unwrap();

        let hits = scan_unreadable(&conn);
        assert_eq!(
            hits.len(),
            1,
            "the misspelled key must be reported: {hits:?}"
        );
        assert_eq!(hits[0].unit_name, "photos");
        assert!(
            hits[0].reason.contains("min_copiez"),
            "the reason must name the offending key, not just say 'unreadable': {}",
            hits[0].reason
        );
        assert!(
            scan(&conn).is_empty(),
            "an unreadable dotfile is not a SHADOWING dotfile -- the two scans \
             answer different questions"
        );
    }

    use super::*;
    use crate::unit::dotfile::UnitDotfile;
    use tempfile::TempDir;

    fn fresh_conn() -> Connection {
        crate::db::open_memory().unwrap()
    }

    fn insert_unit(conn: &Connection, name: &str, path: &str) {
        conn.execute("INSERT INTO tenants (name) VALUES ('alice')", [])
            .ok();
        let tenant_id: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 'alice'", [], |row| {
                row.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, checksum_mode, encrypt)
             VALUES (?1, ?2, ?3, ?4, 'mtime_size', 1)",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), name, tenant_id, path],
        )
        .unwrap();
    }

    fn base_dotfile() -> UnitDotfile {
        UnitDotfile {
            uuid: uuid::Uuid::new_v4().to_string(),
            name: "u".into(),
            created: "2026-01-01T00:00:00Z".into(),
            tags: vec![],
            tenant: "alice".into(),
            archive_set: None,
            checksum_mode: None,
            compression: None,
            compression_level: None,
            slice_size: None,
            warehouse_copies: None,
            copies_at: None,
            exclude_patterns: vec![],
        }
    }

    #[test]
    fn unit_with_policy_bearing_dotfile_is_reported() {
        let conn = fresh_conn();
        let tmp = TempDir::new().unwrap();
        let mut df = base_dotfile();
        df.compression = Some("gzip".into());
        dotfile::write_dotfile(&tmp.path().join(".tapectl-unit.toml"), &df).unwrap();

        insert_unit(&conn, "photos", tmp.path().to_str().unwrap());

        let hits = scan(&conn);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].unit_name, "photos");
        assert!(hits[0].compression_set);
        assert!(!hits[0].checksum_mode_set);
    }

    #[test]
    fn unit_with_policy_free_dotfile_is_not_reported() {
        let conn = fresh_conn();
        let tmp = TempDir::new().unwrap();
        let df = base_dotfile();
        dotfile::write_dotfile(&tmp.path().join(".tapectl-unit.toml"), &df).unwrap();

        insert_unit(&conn, "docs", tmp.path().to_str().unwrap());

        assert!(scan(&conn).is_empty());
    }

    #[test]
    fn unit_with_no_dotfile_is_not_reported() {
        let conn = fresh_conn();
        let tmp = TempDir::new().unwrap();

        insert_unit(&conn, "orphan", tmp.path().to_str().unwrap());

        assert!(scan(&conn).is_empty());
    }
}
