use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;

use super::events;
use super::models::{EncryptionKey, Tenant, Unit};

// ── Tenants ──

pub fn insert_tenant(
    conn: &Connection,
    name: &str,
    description: Option<&str>,
    is_operator: bool,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO tenants (name, description, is_operator) VALUES (?1, ?2, ?3)",
        params![name, description, is_operator],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn get_tenant_by_name(conn: &Connection, name: &str) -> Result<Option<Tenant>> {
    conn.query_row(
        "SELECT id, name, description, is_operator, status, created_at, notes
         FROM tenants WHERE name = ?1",
        params![name],
        |row| {
            Ok(Tenant {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                is_operator: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
                notes: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn get_tenant_by_id(conn: &Connection, id: i64) -> Result<Option<Tenant>> {
    conn.query_row(
        "SELECT id, name, description, is_operator, status, created_at, notes
         FROM tenants WHERE id = ?1",
        params![id],
        |row| {
            Ok(Tenant {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                is_operator: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
                notes: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn list_tenants(conn: &Connection, include_deleted: bool) -> Result<Vec<Tenant>> {
    let sql = if include_deleted {
        "SELECT id, name, description, is_operator, status, created_at, notes
         FROM tenants ORDER BY name"
    } else {
        "SELECT id, name, description, is_operator, status, created_at, notes
         FROM tenants WHERE status != 'deleted' ORDER BY name"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(Tenant {
            id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
            is_operator: row.get(3)?,
            status: row.get(4)?,
            created_at: row.get(5)?,
            notes: row.get(6)?,
        })
    })?;
    let mut tenants = Vec::new();
    for row in rows {
        tenants.push(row?);
    }
    Ok(tenants)
}

pub fn get_operator_tenant(conn: &Connection) -> Result<Option<Tenant>> {
    conn.query_row(
        "SELECT id, name, description, is_operator, status, created_at, notes
         FROM tenants WHERE is_operator = 1 LIMIT 1",
        [],
        |row| {
            Ok(Tenant {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                is_operator: row.get(3)?,
                status: row.get(4)?,
                created_at: row.get(5)?,
                notes: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

// ── Encryption Keys ──

/// Where the private half of a key is as its row is written
/// (`encryption_keys.secret_on_host`, C-1): what tells a key file that is
/// missing from one that was never here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateHalf {
    /// tapectl wrote it to `keys/`: a minted key, or an adopted identity.
    OnThisHost,
    /// Someone else keeps it: `key import` was given the public key alone.
    Elsewhere,
}

#[allow(clippy::too_many_arguments)]
pub fn insert_key(
    conn: &Connection,
    tenant_id: i64,
    alias: &str,
    fingerprint: &str,
    public_key: &str,
    key_type: &str,
    description: Option<&str>,
    private_half: PrivateHalf,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type,
                                      description, secret_on_host)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            tenant_id,
            alias,
            fingerprint,
            public_key,
            key_type,
            description,
            private_half == PrivateHalf::OnThisHost
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn list_keys_for_tenant(conn: &Connection, tenant_id: i64) -> Result<Vec<EncryptionKey>> {
    let mut stmt = conn.prepare(
        "SELECT id, tenant_id, alias, fingerprint, public_key, key_type,
                is_active, created_at, description, is_escrow
         FROM encryption_keys WHERE tenant_id = ?1 ORDER BY alias",
    )?;
    let rows = stmt.query_map(params![tenant_id], |row| {
        Ok(EncryptionKey {
            id: row.get(0)?,
            tenant_id: row.get(1)?,
            alias: row.get(2)?,
            fingerprint: row.get(3)?,
            public_key: row.get(4)?,
            key_type: row.get(5)?,
            is_active: row.get(6)?,
            created_at: row.get(7)?,
            description: row.get(8)?,
            is_escrow: row.get(9)?,
        })
    })?;
    let mut keys = Vec::new();
    for row in rows {
        keys.push(row?);
    }
    Ok(keys)
}

/// Active, ordinary (non-escrow) keys for a tenant. The permanent escrow
/// recipient (ADR-0005) is deliberately excluded here even when its row's
/// `tenant_id` happens to be the operator's: this is the set that `key
/// rotate` deactivates and that recipient-list assembly starts from before
/// `recipient_list_with_escrow` appends the escrow key exactly once. Without
/// this exclusion the escrow key would ride along silently whenever it
/// shares a tenant_id with the operator, and `key rotate --tenant <operator>`
/// would deactivate it.
pub fn get_active_keys_for_tenant(conn: &Connection, tenant_id: i64) -> Result<Vec<EncryptionKey>> {
    let mut stmt = conn.prepare(
        "SELECT id, tenant_id, alias, fingerprint, public_key, key_type,
                is_active, created_at, description, is_escrow
         FROM encryption_keys
         WHERE tenant_id = ?1 AND is_active = 1 AND is_escrow = 0
         ORDER BY alias",
    )?;
    let rows = stmt.query_map(params![tenant_id], |row| {
        Ok(EncryptionKey {
            id: row.get(0)?,
            tenant_id: row.get(1)?,
            alias: row.get(2)?,
            fingerprint: row.get(3)?,
            public_key: row.get(4)?,
            key_type: row.get(5)?,
            is_active: row.get(6)?,
            created_at: row.get(7)?,
            description: row.get(8)?,
            is_escrow: row.get(9)?,
        })
    })?;
    let mut keys = Vec::new();
    for row in rows {
        keys.push(row?);
    }
    Ok(keys)
}

pub fn get_key_by_alias(conn: &Connection, alias: &str) -> Result<Option<EncryptionKey>> {
    conn.query_row(
        "SELECT id, tenant_id, alias, fingerprint, public_key, key_type,
                is_active, created_at, description, is_escrow
         FROM encryption_keys WHERE alias = ?1",
        params![alias],
        |row| {
            Ok(EncryptionKey {
                id: row.get(0)?,
                tenant_id: row.get(1)?,
                alias: row.get(2)?,
                fingerprint: row.get(3)?,
                public_key: row.get(4)?,
                key_type: row.get(5)?,
                is_active: row.get(6)?,
                created_at: row.get(7)?,
                description: row.get(8)?,
                is_escrow: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// The key row carrying `fingerprint`, whatever its state — active or
/// deactivated, ordinary or escrow (issue #350). `encryption_keys.fingerprint`
/// is UNIQUE, so `key import` asks this BEFORE inserting and can say which key
/// a public key already is, instead of surfacing SQLite's constraint error.
pub fn get_key_by_fingerprint(
    conn: &Connection,
    fingerprint: &str,
) -> Result<Option<EncryptionKey>> {
    conn.query_row(
        "SELECT id, tenant_id, alias, fingerprint, public_key, key_type,
                is_active, created_at, description, is_escrow
         FROM encryption_keys WHERE fingerprint = ?1",
        params![fingerprint],
        |row| {
            Ok(EncryptionKey {
                id: row.get(0)?,
                tenant_id: row.get(1)?,
                alias: row.get(2)?,
                fingerprint: row.get(3)?,
                public_key: row.get(4)?,
                key_type: row.get(5)?,
                is_active: row.get(6)?,
                created_at: row.get(7)?,
                description: row.get(8)?,
                is_escrow: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Make a deactivated ordinary key a recipient again (`key import
/// --reactivate`, issue #350). Guarded in SQL as well as by the caller: only
/// a row that is currently inactive and is not the escrow row changes.
/// Returns the number of rows changed (0 or 1).
pub fn reactivate_key(conn: &Connection, key_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE encryption_keys SET is_active = 1
         WHERE id = ?1 AND is_active = 0 AND is_escrow = 0",
        params![key_id],
    )?)
}

// ── Escrow recipient (ADR-0005) ──

/// Insert the escrow key row: public key only, `is_escrow=1`, `is_active=1`.
/// The secret half is never passed here — it must never touch the database.
/// Callers must check `escrow_key_exists` first; ADR-0005 permits exactly one
/// permanent escrow identity for the life of the archive.
pub fn insert_escrow_key(
    conn: &Connection,
    tenant_id: i64,
    alias: &str,
    fingerprint: &str,
    public_key: &str,
    description: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO encryption_keys
            (tenant_id, alias, fingerprint, public_key, key_type, is_active, is_escrow, description,
             secret_on_host)
         VALUES (?1, ?2, ?3, ?4, 'primary', 1, 1, ?5, 0)",
        params![tenant_id, alias, fingerprint, public_key, description],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Whether an escrow row already exists, active or not. Used by `key
/// generate --escrow` / `key import --escrow` to refuse a second
/// registration (ADR-0005: exactly one permanent escrow identity, ever —
/// replacing it is a deliberate, separate, documented act, not a re-run of
/// this command). Deliberately independent of `is_active` so a
/// hypothetically-deactivated escrow row still blocks minting a second one.
pub fn escrow_key_exists(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM encryption_keys WHERE is_escrow = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// The permanent escrow recipient's public key (ADR-0005), if one is
/// registered and active — the single `is_escrow=1 AND is_active=1` row.
/// Used both to build recipient lists (`recipient_list_with_escrow`) and as
/// `key rotate`'s precondition (rotation refuses when this is `None`).
pub fn escrow_public_key(conn: &Connection) -> Result<Option<String>> {
    conn.query_row(
        "SELECT public_key FROM encryption_keys WHERE is_escrow = 1 AND is_active = 1 LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// `base` and then the escrow recipient's public key if one is registered,
/// each key once, where it first appears
/// ([`crate::crypto::recipient::distinct_recipients`], item 336 plan step
/// 10: an operator-owned unit's `base` holds the operator's keys twice).
/// Idempotent — safe to call more than once on the same list. The staging
/// slice encryption path (`src/staging/mod.rs`) routes its recipient list
/// through it (ADR-0005); the envelopes `volume write` seals take theirs from
/// `volume::build::envelope_recipients`, which has the escrow in hand and
/// makes the same list the same way.
pub fn recipient_list_with_escrow(conn: &Connection, base: Vec<String>) -> Result<Vec<String>> {
    let escrow = escrow_public_key(conn)?;
    Ok(crate::crypto::recipient::distinct_recipients(
        base.into_iter().chain(escrow),
    ))
}

// ── Archive Sets (issue #48) ──

/// Look up an archive set's id by name. `Ok(None)` means no such archive
/// set exists — callers that must reject an unknown name outright (`unit
/// init --archive-set`, `unit discover`) go through [`resolve_archive_set`]
/// instead, which wraps this with validation and a helpful error.
pub fn get_archive_set_id_by_name(conn: &Connection, name: &str) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM archive_sets WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Every archive set name currently defined, alphabetically — used to hint
/// an operator who mistyped `--archive-set` in [`resolve_archive_set`]'s
/// error message.
pub fn list_archive_set_names(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM archive_sets ORDER BY name")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    let mut names = Vec::new();
    for row in rows {
        names.push(row?);
    }
    Ok(names)
}

/// Resolve an optional `--archive-set` name to its id, validating existence.
///
/// `None` in always resolves to `Ok(None)` — a unit with no archive set is
/// the common case and must keep working exactly as before (issue #48).
/// `Some(name)` in must name a real row, or this errors naming the unknown
/// set and (when any are defined) listing the known ones — a typo must
/// never be silently accepted and left permanently inert, which is exactly
/// the failure mode issue #48 diagnosed for `units.archive_set_id`.
pub fn resolve_archive_set(conn: &Connection, name: Option<&str>) -> Result<Option<i64>> {
    let name = match name {
        Some(n) => n,
        None => return Ok(None),
    };
    match get_archive_set_id_by_name(conn, name)? {
        Some(id) => Ok(Some(id)),
        None => {
            let known = list_archive_set_names(conn)?;
            let hint = if known.is_empty() {
                " (no archive sets are defined yet — see `tapectl archive-set create`)".to_string()
            } else {
                format!(" (known archive sets: {})", known.join(", "))
            };
            Err(crate::error::TapectlError::Other(format!(
                "unknown archive set \"{name}\"{hint}"
            )))
        }
    }
}

// ── Units ──

#[allow(clippy::too_many_arguments)]
pub fn insert_unit(
    conn: &Connection,
    uuid: &str,
    name: &str,
    tenant_id: i64,
    archive_set_id: Option<i64>,
    current_path: &str,
    checksum_mode: &str,
    encrypt: bool,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, archive_set_id, current_path, checksum_mode, encrypt)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            uuid,
            name,
            tenant_id,
            archive_set_id,
            current_path,
            checksum_mode,
            encrypt
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn get_unit_by_name(conn: &Connection, name: &str) -> Result<Option<Unit>> {
    conn.query_row(
        "SELECT id, uuid, name, tenant_id, archive_set_id, current_path,
                checksum_mode, encrypt, status, created_at, last_scanned, notes,
                copies_at_frozen
         FROM units WHERE name = ?1",
        params![name],
        |row| {
            Ok(Unit {
                id: row.get(0)?,
                uuid: row.get(1)?,
                name: row.get(2)?,
                tenant_id: row.get(3)?,
                archive_set_id: row.get(4)?,
                current_path: row.get(5)?,
                checksum_mode: row.get(6)?,
                encrypt: row.get(7)?,
                status: row.get(8)?,
                created_at: row.get(9)?,
                last_scanned: row.get(10)?,
                notes: row.get(11)?,
                copies_at_frozen: row.get(12)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn get_unit_by_uuid(conn: &Connection, uuid: &str) -> Result<Option<Unit>> {
    conn.query_row(
        "SELECT id, uuid, name, tenant_id, archive_set_id, current_path,
                checksum_mode, encrypt, status, created_at, last_scanned, notes,
                copies_at_frozen
         FROM units WHERE uuid = ?1",
        params![uuid],
        |row| {
            Ok(Unit {
                id: row.get(0)?,
                uuid: row.get(1)?,
                name: row.get(2)?,
                tenant_id: row.get(3)?,
                archive_set_id: row.get(4)?,
                current_path: row.get(5)?,
                checksum_mode: row.get(6)?,
                encrypt: row.get(7)?,
                status: row.get(8)?,
                created_at: row.get(9)?,
                last_scanned: row.get(10)?,
                notes: row.get(11)?,
                copies_at_frozen: row.get(12)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn get_unit_by_path(conn: &Connection, path: &str) -> Result<Option<Unit>> {
    conn.query_row(
        "SELECT id, uuid, name, tenant_id, archive_set_id, current_path,
                checksum_mode, encrypt, status, created_at, last_scanned, notes,
                copies_at_frozen
         FROM units WHERE current_path = ?1",
        params![path],
        |row| {
            Ok(Unit {
                id: row.get(0)?,
                uuid: row.get(1)?,
                name: row.get(2)?,
                tenant_id: row.get(3)?,
                archive_set_id: row.get(4)?,
                current_path: row.get(5)?,
                checksum_mode: row.get(6)?,
                encrypt: row.get(7)?,
                status: row.get(8)?,
                created_at: row.get(9)?,
                last_scanned: row.get(10)?,
                notes: row.get(11)?,
                copies_at_frozen: row.get(12)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn list_units(
    conn: &Connection,
    tenant_id: Option<i64>,
    status_filter: Option<&str>,
) -> Result<Vec<Unit>> {
    let mut sql = String::from(
        "SELECT id, uuid, name, tenant_id, archive_set_id, current_path,
                checksum_mode, encrypt, status, created_at, last_scanned, notes,
                copies_at_frozen
         FROM units WHERE 1=1",
    );
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(tid) = tenant_id {
        sql.push_str(" AND tenant_id = ?");
        param_values.push(Box::new(tid));
    }
    if let Some(status) = status_filter {
        sql.push_str(" AND status = ?");
        param_values.push(Box::new(status.to_string()));
    }
    sql.push_str(" ORDER BY name");

    let params: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), |row| {
        Ok(Unit {
            id: row.get(0)?,
            uuid: row.get(1)?,
            name: row.get(2)?,
            tenant_id: row.get(3)?,
            archive_set_id: row.get(4)?,
            current_path: row.get(5)?,
            checksum_mode: row.get(6)?,
            encrypt: row.get(7)?,
            status: row.get(8)?,
            created_at: row.get(9)?,
            last_scanned: row.get(10)?,
            notes: row.get(11)?,
            copies_at_frozen: row.get(12)?,
        })
    })?;
    let mut units = Vec::new();
    for row in rows {
        units.push(row?);
    }
    Ok(units)
}

pub fn update_unit_name(conn: &Connection, unit_id: i64, new_name: &str) -> Result<()> {
    let old_name: Option<String> = conn
        .query_row(
            "SELECT name FROM units WHERE id = ?1",
            params![unit_id],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "UPDATE units SET name = ?1 WHERE id = ?2",
        params![new_name, unit_id],
    )?;
    events::log_field_change(
        conn,
        "unit",
        unit_id,
        new_name,
        "rename",
        "name",
        old_name.as_deref(),
        new_name,
        None,
    )?;
    Ok(())
}

pub fn update_unit_path(conn: &Connection, unit_id: i64, path: &str) -> Result<()> {
    let (name, old_path): (String, Option<String>) = conn.query_row(
        "SELECT name, current_path FROM units WHERE id = ?1",
        params![unit_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    conn.execute(
        "UPDATE units SET current_path = ?1 WHERE id = ?2",
        params![path, unit_id],
    )?;
    // Record path history
    conn.execute(
        "INSERT INTO unit_path_history (unit_id, path) VALUES (?1, ?2)",
        params![unit_id, path],
    )?;
    events::log_field_change(
        conn,
        "unit",
        unit_id,
        &name,
        "path_change",
        "current_path",
        old_path.as_deref(),
        path,
        None,
    )?;
    Ok(())
}

/// One row of a unit's path trail: where it moved to, and when that move
/// was recorded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnitPathRecord {
    pub path: String,
    /// `unit_path_history.observed_at` — when the unit was recorded AT this
    /// path, not when it left it. The table has no departure timestamp and
    /// inventing one would be a guess.
    pub observed_at: String,
}

/// The paths this unit occupied BEFORE its current one, most recent first.
///
/// Issue #150: `unit_path_history` has been written on every rename since
/// 001_initial.sql and read by nothing but its own unit test — a unit that
/// moved twice had the trail on disk and no way to see it.
///
/// Two properties of the table shape what this can return, and both are
/// facts about the data, not choices made here:
///
/// - It records DESTINATIONS ([`update_unit_path`] inserts the new path),
///   so the most recent row is the unit's current path and is dropped here.
///   Everything behind it is a genuine prior location.
/// - `unit init` and `collection sync`'s creation (`write_new_unit`) record
///   the first path (a `path_change` event beside `created`); `unit
///   discover` writes no row, so a unit it adopted has its FIRST path absent
///   from the trail unless it has since moved away from it and back. That is
///   unrecoverable after the fact; this does not paper over it by
///   synthesising a row.
pub fn unit_path_history(conn: &Connection, unit_id: i64) -> Result<Vec<UnitPathRecord>> {
    let current: Option<String> = conn.query_row(
        "SELECT current_path FROM units WHERE id = ?1",
        params![unit_id],
        |row| row.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT path, observed_at FROM unit_path_history
         WHERE unit_id = ?1
         ORDER BY id DESC",
    )?;
    let mut rows: Vec<UnitPathRecord> = stmt
        .query_map(params![unit_id], |row| {
            Ok(UnitPathRecord {
                path: row.get(0)?,
                observed_at: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    // Drop the head iff it is where the unit is NOW — ordered by `id`, not
    // `observed_at`, because two moves inside the same second share a
    // timestamp and only the rowid orders them correctly.
    if rows.first().map(|r| r.path.as_str()) == current.as_deref() {
        rows.remove(0);
    }
    Ok(rows)
}

// ── Tags ──

pub fn get_or_create_tag(conn: &Connection, name: &str) -> Result<i64> {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM tags WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    conn.execute("INSERT INTO tags (name) VALUES (?1)", params![name])?;
    Ok(conn.last_insert_rowid())
}

pub fn add_tag_to_unit(conn: &Connection, unit_id: i64, tag_name: &str) -> Result<()> {
    let tag_id = get_or_create_tag(conn, tag_name)?;
    conn.execute(
        "INSERT OR IGNORE INTO unit_tags (unit_id, tag_id) VALUES (?1, ?2)",
        params![unit_id, tag_id],
    )?;
    Ok(())
}

pub fn remove_tag_from_unit(conn: &Connection, unit_id: i64, tag_name: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM unit_tags WHERE unit_id = ?1
         AND tag_id = (SELECT id FROM tags WHERE name = ?2)",
        params![unit_id, tag_name],
    )?;
    Ok(())
}

pub fn get_tags_for_unit(conn: &Connection, unit_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT t.name FROM tags t
         JOIN unit_tags ut ON ut.tag_id = t.id
         WHERE ut.unit_id = ?1 ORDER BY t.name",
    )?;
    let rows = stmt.query_map(params![unit_id], |row| row.get(0))?;
    let mut tags = Vec::new();
    for row in rows {
        tags.push(row?);
    }
    Ok(tags)
}

/// The tenant's units whose data may still exist anywhere: every status
/// `audit` judges ([`crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING`]), a
/// tape-only or a missing unit as much as an active one, since tape copies
/// made under the tenant's keys may still exist (LC-3, #613; ADR-0012 item
/// 323). `tenant delete` refuses while this is above zero.
pub fn count_judged_units_for_tenant(conn: &Connection, tenant_id: i64) -> Result<i64> {
    let statuses = crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM units WHERE tenant_id = ?1 AND status IN ({statuses})"),
        params![tenant_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

/// Check if any unit in the database has a path that is a parent or child of the given path.
#[cfg(test)]
pub fn check_nesting_conflict(conn: &Connection, path: &str) -> Result<Option<String>> {
    check_nesting_conflict_excluding(conn, path, None)
}

/// Same as `check_nesting_conflict`, but skips the row whose `units.id`
/// matches `exclude_unit_id` (issue #52). This is what lets
/// `snapshot_create` reuse the nesting predicate for an already-registered
/// unit without tripping on the unit's own row (`check_path == existing`
/// makes `starts_with` true for a unit against itself). Exclusion is by
/// unit id, never by comparing paths — two units can legitimately share a
/// `current_path` after a bad `unit discover`, and that must still be
/// reported as a conflict.
pub fn check_nesting_conflict_excluding(
    conn: &Connection,
    path: &str,
    exclude_unit_id: Option<i64>,
) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT id, name, current_path FROM units")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;

    let check_path = std::path::Path::new(path);
    for row in rows {
        let (id, name, existing_path) = row?;
        if Some(id) == exclude_unit_id {
            continue;
        }
        if let Some(existing) = existing_path {
            let existing = std::path::Path::new(&existing);
            if check_path.starts_with(existing) {
                return Ok(Some(format!(
                    "{path} is inside existing unit \"{name}\" at {}",
                    existing.display()
                )));
            }
            if existing.starts_with(check_path) {
                return Ok(Some(format!(
                    "existing unit \"{name}\" at {} is inside {path}",
                    existing.display()
                )));
            }
        }
    }
    Ok(None)
}

// ── Volumes ──

/// The id of the volume labelled `label`, or `None` when the catalog has no
/// such volume. A failing query is an error, never a "not found".
pub fn volume_id(conn: &Connection, label: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM volumes WHERE label = ?1",
            params![label],
            |r| r.get(0),
        )
        .optional()?)
}

// ── Cartridges ──

/// A registered cartridge, as a `<CARTRIDGE>` argument named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CartridgeRef {
    pub id: i64,
    /// The sticker it wears now (a relabelable label, ADR-0012).
    pub barcode: String,
    /// The serial its chip reported, once one was read: its identity.
    pub serial_number: Option<String>,
}

/// The one lookup behind every `<CARTRIDGE>` argument (ADR-0012 item 208): a
/// barcode, or the chip serial. The barcode is tried first, then the serial
/// the chip reported (`serial_number`); an operator's claimed serial
/// (`operator_serial`) is never an identity and is not looked at.
///
/// `Ok(None)` when no cartridge has it, so each command keeps its own "not
/// found". An argument that is one cartridge's barcode and another's chip
/// serial is refused naming both: either could be meant, and tapectl does not
/// guess which.
pub fn find_cartridge(conn: &Connection, arg: &str) -> Result<Option<CartridgeRef>> {
    let arg = arg.trim();
    let by = |column: &str| -> Result<Option<CartridgeRef>> {
        // `column` is one of the two literals below, never operator input.
        Ok(conn
            .query_row(
                &format!("SELECT id, barcode, serial_number FROM cartridges WHERE {column} = ?1"),
                params![arg],
                |r| {
                    Ok(CartridgeRef {
                        id: r.get(0)?,
                        barcode: r.get(1)?,
                        serial_number: r.get(2)?,
                    })
                },
            )
            .optional()?)
    };
    let by_barcode = by("barcode")?;
    let by_serial = by("serial_number")?;
    match (by_barcode, by_serial) {
        (Some(b), Some(s)) if b.id != s.id => Err(crate::error::TapectlError::Other(format!(
            "\"{arg}\" names two cartridges: the one wearing barcode \"{arg}\" (chip serial {}), \
             and the one whose chip serial is {arg} (barcode \"{}\"). Name it by the other: \
             `tapectl cartridge list` shows both.",
            b.serial_number.as_deref().unwrap_or("not read yet"),
            s.barcode
        ))),
        (Some(b), _) => Ok(Some(b)),
        (None, s) => Ok(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cartridge(conn: &Connection, barcode: &str, serial: Option<&str>) -> i64 {
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, serial_number)
             VALUES (?1, 'LTO-6', 2500000000000, ?2)",
            params![barcode, serial],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// ADR-0012 item 208: a `<CARTRIDGE>` is a barcode or the chip serial.
    #[test]
    fn a_cartridge_is_found_by_its_barcode_or_its_chip_serial() {
        let conn = fresh_conn();
        let id = cartridge(&conn, "L6-0001", Some("EW7VWMVKF6"));
        let by_barcode = find_cartridge(&conn, "L6-0001").unwrap().unwrap();
        let by_serial = find_cartridge(&conn, " EW7VWMVKF6 ").unwrap().unwrap();
        assert_eq!(by_barcode.id, id);
        assert_eq!(by_serial, by_barcode);
        assert_eq!(by_serial.barcode, "L6-0001");
        assert!(find_cartridge(&conn, "L6-0002").unwrap().is_none());
    }

    /// An operator's claimed serial is not the chip's, and names nothing.
    #[test]
    fn an_operator_claimed_serial_names_no_cartridge() {
        let conn = fresh_conn();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, operator_serial)
             VALUES ('A001L6', 'LTO-6', 2500000000000, 'CLAIMED1')",
            [],
        )
        .unwrap();
        assert!(find_cartridge(&conn, "CLAIMED1").unwrap().is_none());
    }

    /// One cartridge's barcode that is another's chip serial is refused,
    /// naming both.
    #[test]
    fn a_name_that_is_one_cartridges_barcode_and_anothers_serial_is_refused() {
        let conn = fresh_conn();
        cartridge(&conn, "X1", None);
        cartridge(&conn, "L6-0002", Some("X1"));
        let err = find_cartridge(&conn, "X1").unwrap_err().to_string();
        assert!(
            err.contains("names two cartridges") && err.contains("\"L6-0002\""),
            "{err}"
        );
        // Its own barcode and serial agreeing is no ambiguity.
        cartridge(&conn, "S9", Some("S9"));
        assert_eq!(find_cartridge(&conn, "S9").unwrap().unwrap().barcode, "S9");
    }

    fn fresh_conn() -> Connection {
        // Full ordered migration chain (issue #44) — was a hand-applied
        // 001-only snapshot.
        crate::db::open_memory().unwrap()
    }

    #[test]
    fn insert_and_get_tenant_by_name() {
        let conn = fresh_conn();
        let id = insert_tenant(&conn, "alice", Some("test user"), false).unwrap();
        assert!(id > 0);
        let got = get_tenant_by_name(&conn, "alice").unwrap().unwrap();
        assert_eq!(got.id, id);
        assert_eq!(got.name, "alice");
        assert_eq!(got.description.as_deref(), Some("test user"));
        assert!(!got.is_operator);
    }

    #[test]
    fn get_tenant_by_name_missing() {
        let conn = fresh_conn();
        assert!(get_tenant_by_name(&conn, "nope").unwrap().is_none());
    }

    #[test]
    fn get_operator_tenant_finds_only_operator() {
        let conn = fresh_conn();
        insert_tenant(&conn, "alice", None, false).unwrap();
        let op_id = insert_tenant(&conn, "operator", None, true).unwrap();
        let op = get_operator_tenant(&conn).unwrap().unwrap();
        assert_eq!(op.id, op_id);
        assert!(op.is_operator);
    }

    #[test]
    fn update_unit_name_and_path_and_history() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        let uid = insert_unit(
            &conn,
            "u-uuid",
            "origname",
            tid,
            None,
            "/old/path",
            "mtime_size",
            true,
        )
        .unwrap();

        update_unit_name(&conn, uid, "newname").unwrap();
        let u = get_unit_by_name(&conn, "newname").unwrap().unwrap();
        assert_eq!(u.id, uid);
        assert!(get_unit_by_name(&conn, "origname").unwrap().is_none());

        update_unit_path(&conn, uid, "/new/path").unwrap();
        let u = get_unit_by_path(&conn, "/new/path").unwrap().unwrap();
        assert_eq!(u.id, uid);

        let history: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM unit_path_history WHERE unit_id = ?1",
                params![uid],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(history, 1);
    }

    /// Issue #150: the trail is readable, ordered newest-first, and does
    /// not include where the unit is right now.
    #[test]
    fn unit_path_history_returns_prior_paths_newest_first() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        let uid = insert_unit(
            &conn,
            "u-uuid",
            "u",
            tid,
            None,
            "/path/a",
            "mtime_size",
            true,
        )
        .unwrap();

        // `unit init` writes no history row, so /path/a is NOT in the trail
        // — the one thing this function cannot recover, asserted here so
        // nobody later "fixes" it by synthesising a row.
        assert!(unit_path_history(&conn, uid).unwrap().is_empty());

        update_unit_path(&conn, uid, "/path/b").unwrap();
        update_unit_path(&conn, uid, "/path/c").unwrap();

        let history = unit_path_history(&conn, uid).unwrap();
        let paths: Vec<&str> = history.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/path/b"],
            "the current path must not be listed as a prior one"
        );
        assert!(!history[0].observed_at.is_empty());
    }

    /// Two moves in the same second share an `observed_at`, so the ordering
    /// (and therefore which row is dropped as "current") must come from the
    /// rowid. Ordering by the timestamp would make this non-deterministic.
    #[test]
    fn unit_path_history_orders_by_rowid_not_timestamp() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        let uid = insert_unit(&conn, "u-uuid", "u", tid, None, "/a", "mtime_size", true).unwrap();

        for p in ["/b", "/c", "/d"] {
            update_unit_path(&conn, uid, p).unwrap();
        }
        let paths: Vec<String> = unit_path_history(&conn, uid)
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(paths, vec!["/c".to_string(), "/b".to_string()]);
    }

    #[test]
    fn get_or_create_tag_is_idempotent() {
        let conn = fresh_conn();
        let a = get_or_create_tag(&conn, "media").unwrap();
        let b = get_or_create_tag(&conn, "media").unwrap();
        assert_eq!(a, b);
        let c = get_or_create_tag(&conn, "photos").unwrap();
        assert_ne!(a, c);
    }

    #[test]
    fn add_and_remove_tag_for_unit() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        let uid = insert_unit(&conn, "u1", "u1", tid, None, "/p", "mtime_size", true).unwrap();

        add_tag_to_unit(&conn, uid, "media").unwrap();
        add_tag_to_unit(&conn, uid, "media").unwrap(); // idempotent via INSERT OR IGNORE
        add_tag_to_unit(&conn, uid, "photos").unwrap();
        let tags = get_tags_for_unit(&conn, uid).unwrap();
        assert_eq!(tags, vec!["media".to_string(), "photos".to_string()]);

        remove_tag_from_unit(&conn, uid, "media").unwrap();
        let tags = get_tags_for_unit(&conn, uid).unwrap();
        assert_eq!(tags, vec!["photos".to_string()]);
    }

    /// LC-3 (#613): every unit `audit` judges counts against `tenant
    /// delete`, whatever its status; another tenant's units do not.
    #[test]
    fn count_judged_units_for_tenant_counts_every_status_audit_judges() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        let other = insert_tenant(&conn, "other", None, false).unwrap();
        for (i, status) in crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING
            .iter()
            .enumerate()
        {
            let name = format!("u{i}");
            insert_unit(
                &conn,
                &name,
                &name,
                tid,
                None,
                &format!("/{name}"),
                "mtime_size",
                true,
            )
            .unwrap();
            conn.execute(
                "UPDATE units SET status = ?1 WHERE name = ?2",
                params![status, name],
            )
            .unwrap();
        }
        insert_unit(&conn, "x", "x", other, None, "/x", "mtime_size", true).unwrap();
        assert_eq!(
            count_judged_units_for_tenant(&conn, tid).unwrap(),
            crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING.len() as i64
        );
        assert_eq!(count_judged_units_for_tenant(&conn, other).unwrap(), 1);
    }

    #[test]
    fn check_nesting_conflict_detects_parent_and_child() {
        let conn = fresh_conn();
        let tid = insert_tenant(&conn, "op", None, true).unwrap();
        insert_unit(
            &conn,
            "u1",
            "u1",
            tid,
            None,
            "/data/photos",
            "mtime_size",
            true,
        )
        .unwrap();

        // Child-of-existing
        assert!(check_nesting_conflict(&conn, "/data/photos/2024")
            .unwrap()
            .is_some());
        // Parent-of-existing
        assert!(check_nesting_conflict(&conn, "/data").unwrap().is_some());
        // Unrelated
        assert!(check_nesting_conflict(&conn, "/other").unwrap().is_none());
    }

    // ── Escrow recipient (ADR-0005) ──
    // `encryption_keys.is_escrow` only exists from migration 003 on. These
    // used to need a separate `fresh_conn_full` helper because `fresh_conn`
    // hand-applied a 001-only snapshot; since issue #44 every fixture runs
    // the real ordered chain, so the distinction is gone and keeping two
    // names would imply a schema difference that no longer exists.

    #[test]
    fn escrow_public_key_and_exists_are_none_when_absent() {
        let conn = fresh_conn();
        assert_eq!(escrow_public_key(&conn).unwrap(), None);
        assert!(!escrow_key_exists(&conn).unwrap());
    }

    #[test]
    fn escrow_public_key_found_after_insert() {
        let conn = fresh_conn();
        let op_id = insert_tenant(&conn, "op", None, true).unwrap();
        insert_escrow_key(&conn, op_id, "op-escrow", "age1fake", "age1fake", None).unwrap();

        assert!(escrow_key_exists(&conn).unwrap());
        assert_eq!(
            escrow_public_key(&conn).unwrap(),
            Some("age1fake".to_string())
        );
    }

    #[test]
    fn recipient_list_with_escrow_appends_when_present_and_no_ops_when_absent() {
        let conn = fresh_conn();
        let base = vec!["age1tenant".to_string()];

        // No escrow registered yet: list passes through unchanged.
        let unchanged = recipient_list_with_escrow(&conn, base.clone()).unwrap();
        assert_eq!(unchanged, base);

        let op_id = insert_tenant(&conn, "op", None, true).unwrap();
        insert_escrow_key(&conn, op_id, "op-escrow", "age1esc", "age1esc", None).unwrap();

        let augmented = recipient_list_with_escrow(&conn, base).unwrap();
        assert_eq!(
            augmented,
            vec!["age1tenant".to_string(), "age1esc".to_string()]
        );
    }

    #[test]
    fn recipient_list_with_escrow_does_not_duplicate() {
        let conn = fresh_conn();
        let op_id = insert_tenant(&conn, "op", None, true).unwrap();
        insert_escrow_key(&conn, op_id, "op-escrow", "age1esc", "age1esc", None).unwrap();

        // Base already contains the escrow key (e.g. a caller re-running the
        // helper on an already-augmented list) — must not duplicate it.
        let base = vec!["age1tenant".to_string(), "age1esc".to_string()];
        let result = recipient_list_with_escrow(&conn, base.clone()).unwrap();
        assert_eq!(result, base);
    }

    /// Item 336, plan step 10: a unit the operator tenant owns chains the
    /// operator's keys twice (the tenant's, then the operator's). Each key is
    /// one recipient, kept where it first appears, so it neither counts twice
    /// toward `crypto::recipient::MAX_RECIPIENTS` nor gives age a stanza
    /// twice.
    #[test]
    fn recipient_list_with_escrow_names_each_key_once_in_first_order() {
        let conn = fresh_conn();
        let op_id = insert_tenant(&conn, "op", None, true).unwrap();
        insert_escrow_key(&conn, op_id, "op-escrow", "age1esc", "age1esc", None).unwrap();
        let base: Vec<String> = ["age1p", "age1b", "age1p", "age1b"]
            .iter()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(
            recipient_list_with_escrow(&conn, base).unwrap(),
            ["age1p", "age1b", "age1esc"]
        );
        // The usual list, with nothing repeated, is unchanged in order.
        let usual: Vec<String> = ["age1t", "age1p", "age1b"]
            .iter()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(
            recipient_list_with_escrow(&conn, usual).unwrap(),
            ["age1t", "age1p", "age1b", "age1esc"]
        );
    }

    /// The regression this fix exists for: the escrow row's `tenant_id` is
    /// the operator's, so a naive "active keys for tenant" query would
    /// silently include it — doubling it up when `recipient_list_with_escrow`
    /// also appends it, and exposing it to `key rotate --tenant <operator>`'s
    /// deactivation UPDATE. It must be invisible to this query.
    #[test]
    fn get_active_keys_for_tenant_excludes_escrow_row_even_under_operator_tenant() {
        let conn = fresh_conn();
        let op_id = insert_tenant(&conn, "op", None, true).unwrap();
        insert_key(
            &conn,
            op_id,
            "op-primary",
            "fp1",
            "age1primary",
            "primary",
            None,
            PrivateHalf::OnThisHost,
        )
        .unwrap();
        insert_escrow_key(&conn, op_id, "op-escrow", "age1esc", "age1esc", None).unwrap();

        let active = get_active_keys_for_tenant(&conn, op_id).unwrap();
        assert_eq!(
            active.len(),
            1,
            "escrow row must not appear here: {active:?}"
        );
        assert_eq!(active[0].alias, "op-primary");

        // But it IS visible via list_keys_for_tenant (badged in `key list`).
        let all = list_keys_for_tenant(&conn, op_id).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|k| k.is_escrow));
    }
}
