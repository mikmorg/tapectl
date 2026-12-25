use clap::Subcommand;
use rusqlite::Connection;
use serde::Serialize;
use tabled::Tabled;

use crate::cli::Globals;
use crate::config::TapectlPaths;
use crate::db::queries;
use crate::error::Result;

#[derive(Subcommand, Debug)]
pub enum TenantCommands {
    /// Add a tenant, with a new key pair or an adopted one
    ///
    /// Mints a primary and a backup key pair, or adopts an existing identity
    /// with --adopt-key.
    Add {
        /// Tenant name
        name: String,
        /// Description
        #[arg(long, short)]
        description: Option<String>,
        /// Adopt this age identity file as the tenant's primary key
        ///
        /// The SECRET: one AGE-SECRET-KEY-PQ-1… line (age-keygen's comment
        /// lines are kept), used instead of minting a pair. It is stored
        /// byte for byte as keys/<name>-primary.age.key, mode 0600, and is
        /// the tenant's only key: nothing is minted. Refused: anything but
        /// one post-quantum identity (an X25519 one by name), a public key
        /// already registered, and the escrow identity's secret.
        #[arg(long, value_name = "PATH")]
        adopt_key: Option<std::path::PathBuf>,
    },

    /// List all tenants
    List {
        /// Include deleted tenants
        #[arg(long)]
        all: bool,
    },

    /// Show tenant details
    Info {
        /// Tenant name
        name: String,
    },

    /// Reassign all units from one tenant to another
    ///
    /// `--to` must be an active tenant other than SOURCE: a deleted tenant,
    /// an unknown one and SOURCE itself are refused.
    Reassign {
        /// Source tenant name
        source: String,
        /// Destination tenant name
        #[arg(long)]
        to: String,
    },

    /// Delete a tenant (soft delete)
    ///
    /// Refused for the operator tenant, for a tenant already deleted, and
    /// for a tenant that still has units audit judges (active, tape-only or
    /// missing): reassign or retire them first.
    Delete {
        /// Tenant name
        name: String,
    },
}

/// Table-only: `tenant list --json` serializes `db::models::Tenant` directly
/// (already `Serialize`, and richer than this display row -- it carries
/// `id` and the raw `is_operator` bool that `TenantRow` reformats for the
/// table), so there is no hand-rolled JSON derived from `TenantRow` to keep
/// in sync. The `Serialize` derive and its pin below exist for structural
/// parity with the other ten row structs; nothing in `run()` calls it.
#[derive(Tabled, Serialize)]
struct TenantRow {
    #[tabled(rename = "Name")]
    name: String,
    #[tabled(rename = "Status")]
    status: String,
    #[tabled(rename = "Operator")]
    is_operator: String,
    #[tabled(rename = "Created")]
    created_at: String,
    #[tabled(rename = "Description")]
    description: String,
}

/// `tenant list`'s table: borderless, aligned, one header case (ADR-0012
/// item 212).
fn tenant_table(rows: Vec<TenantRow>) -> String {
    crate::render::table(
        &["name", "status", "operator", "created", "description"],
        rows.into_iter()
            .map(|r| vec![r.name, r.status, r.is_operator, r.created_at, r.description])
            .collect(),
    )
}

pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    command: &TenantCommands,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        TenantCommands::Add {
            name,
            description,
            adopt_key,
        } => {
            if let Some(path) = adopt_key {
                return add_adopting(conn, paths, name, description.as_deref(), path, globals);
            }
            // Issue #241: the same facts `add_tenant` itself checks first
            // (with #424's stray key file), reproduced here rather than
            // inside it, so a dry run never generates key material or
            // touches disk. Refuses ahead of the preview, exactly as the
            // real add does.
            if dry_run {
                crate::naming::validate_tenant_name(name)?;
                if queries::get_tenant_by_name(conn, name)?.is_some() {
                    return Err(crate::error::TapectlError::TenantAlreadyExists(
                        name.clone(),
                    ));
                }
                crate::tenant::refuse_stray_key_files(paths, name, crate::tenant::MINTED_ALIASES)?;
                if json_output {
                    crate::render::print_json(&serde_json::json!({"name": name, "dry_run": true}));
                } else {
                    println!(
                        "would create tenant \"{name}\" with primary and backup keys \
                         (DRY RUN — no changes made)"
                    );
                }
                return Ok(());
            }
            let id = crate::tenant::add_tenant(conn, paths, name, description.as_deref(), false)?;
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"id": id, "name": name, "status": "created"}),
                );
            } else {
                println!("tenant \"{name}\" created (id={id}) with primary and backup keys");
            }
        }
        TenantCommands::List { all } => {
            let tenants = queries::list_tenants(conn, *all)?;
            if json_output {
                // Item 212: times in JSON are RFC 3339 with `Z`.
                let mut doc = serde_json::json!(tenants);
                crate::render::json_times(&mut doc);
                crate::render::print_json(&doc);
            } else if tenants.is_empty() {
                println!("no tenants found");
            } else {
                let rows: Vec<TenantRow> = tenants
                    .into_iter()
                    .map(|t| TenantRow {
                        name: t.name,
                        status: t.status,
                        is_operator: if t.is_operator {
                            "yes".into()
                        } else {
                            "".into()
                        },
                        created_at: crate::render::table_time(&t.created_at),
                        description: t.description.unwrap_or_default(),
                    })
                    .collect();
                println!("{}", tenant_table(rows));
            }
        }
        TenantCommands::Info { name } => {
            let tenant = crate::tenant::require_tenant(conn, name)?;
            let keys = queries::list_keys_for_tenant(conn, tenant.id)?;
            if json_output {
                // Item 212: the keys as `key list --json` gives them (the
                // tenant by name), and times RFC 3339 with `Z`.
                let listed: Vec<(String, crate::db::models::EncryptionKey)> =
                    keys.into_iter().map(|k| (tenant.name.clone(), k)).collect();
                let mut doc = serde_json::json!({
                    "tenant": tenant,
                    "keys": crate::cli::key::key_list_json(&listed),
                });
                crate::render::json_times(&mut doc);
                crate::render::print_json(&doc);
            } else {
                println!("Tenant: {}", tenant.name);
                println!("  Status:      {}", tenant.status);
                println!(
                    "  Operator:    {}",
                    if tenant.is_operator { "yes" } else { "no" }
                );
                println!(
                    "  Created:     {}",
                    crate::render::table_time(&tenant.created_at)
                );
                if let Some(ref desc) = tenant.description {
                    println!("  Description: {desc}");
                }
                println!("  Keys:");
                for key in &keys {
                    println!(
                        "    {} [{}] {}  active={}",
                        key.alias,
                        // Issue #363: `escrow` for the escrow key, as `key
                        // list` shows it (#350); its stored type is `primary`.
                        crate::cli::key::displayed_key_type(key),
                        crate::cli::key::truncate_fingerprint(&key.fingerprint),
                        key.is_active,
                    );
                }
            }
        }
        TenantCommands::Reassign { source, to } => {
            let src = crate::tenant::require_tenant(conn, source)?;
            let dst = crate::tenant::require_active_tenant(conn, to)?;
            if src.id == dst.id {
                return Err(crate::error::TapectlError::Other(format!(
                    "cannot reassign tenant \"{source}\" to itself: nothing would move"
                )));
            }
            // Issue #241: both lookups above already refuse an unknown
            // tenant on either side; a dry run counts what would move
            // instead of running the UPDATE.
            //
            // #383: the written copies the destination's own keys cannot
            // open stay that way (they keep their recipients; the operator
            // and escrow keys still open them). Shown, before and after.
            // A destination the catalog holds no key for is not judged
            // (`None`, JSON null): saying "0" or "every copy" would both be
            // a guess.
            let unreadable =
                crate::policy::tenancy::copies_unreadable_after_reassign(conn, src.id, dst.id)?;
            let unreadable_note = match unreadable {
                Some(0) => None,
                Some(n) => Some(format!(
                    "{n} written cop{} of these units cannot be opened by \"{to}\"'s \
                     keys (the operator and escrow keys still open them); `tapectl audit` \
                     names each one as `tenancy`",
                    if n == 1 { "y" } else { "ies" }
                )),
                None => Some(format!(
                    "the catalog holds no key for tenant \"{to}\", so which written copies \
                     of these units its keys can open is not judged; `tapectl key import \
                     --tenant {to} --alias <alias> <public-key-file>` its public key, then \
                     `tapectl audit` judges them"
                )),
            };
            // ADR-0012 item 365 (Q20, review 15 B8-2): the staged sets the
            // destination's keys cannot open, read before the move. Named,
            // never refused: a write puts them on tape as staged.
            let affected = |conn: &Connection| {
                crate::policy::tenancy::staged_sets_unreadable_after_reassign(conn, src.id, dst.id)
            };
            let affected_json = |sets: &Option<Vec<_>>| {
                sets.as_deref()
                    .map(crate::policy::tenancy::staged_sets_json)
            };
            // Read apart from the move's transaction: it looks at the sources.
            let affected_lines = |sets: &Option<Vec<_>>| -> Result<Vec<String>> {
                crate::policy::tenancy::staged_sets_lines(
                    conn,
                    sets.as_deref().unwrap_or_default(),
                    &format!("encrypted without any of \"{to}\"'s keys"),
                )
            };
            if dry_run {
                let affected = affected(conn)?;
                let would_move: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM units WHERE tenant_id = ?1",
                    rusqlite::params![src.id],
                    |r| r.get(0),
                )?;
                if json_output {
                    crate::render::print_json(&serde_json::json!({"from": source, "to": to,
                                           "units_moved": would_move, "dry_run": true,
                                           "copies_unreadable_by_destination": unreadable,
                                           "affected_staged_sets": affected_json(&affected)}));
                } else {
                    println!(
                        "would reassign {} from \"{source}\" to \"{to}\" \
                         (DRY RUN — no changes made)",
                        crate::render::plural(would_move, "unit", "units")
                    );
                    if let Some(note) = &unreadable_note {
                        println!("  {note}");
                    }
                    for line in affected_lines(&affected)? {
                        println!("  {line}");
                    }
                }
                return Ok(());
            }
            let moved_paths: Vec<Option<String>> = conn
                .prepare("SELECT current_path FROM units WHERE tenant_id = ?1")?
                .query_map(rusqlite::params![src.id], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            // A-4 (#613): the move and its audit row in one transaction, and
            // (C-3) the staged sets read in it: a staging that begins
            // meanwhile is among them, or begins after it, with the new
            // tenant's keys.
            let tx = crate::db::busy::immediate_tx(conn)?;
            let affected = affected(&tx)?;
            let moved: usize = tx.execute(
                "UPDATE units SET tenant_id = ?1 WHERE tenant_id = ?2",
                rusqlite::params![dst.id, src.id],
            )?;
            // Issue #243 / ADR-0012's move-event ruling: the value fields
            // carry tenant NAMES on both sides, never a raw id -- a reader
            // of `report events` (and `location.rs`'s mover, the pattern
            // this follows) must never have to query a table the event was
            // supposed to spare them, and an id here would name nothing at
            // all once either tenant is renamed or deleted.
            crate::db::events::log_field_change(
                &tx,
                "tenant",
                src.id,
                source,
                "reassign",
                "tenant",
                Some(source),
                to,
                None,
            )?;
            tx.commit()?;
            // #383: each moved unit's dotfile names its new tenant, so the
            // dotfile and the catalog agree (since #378 the dotfile is not
            // content: this mints no version). Warned, never fatal.
            for path in &moved_paths {
                crate::unit::retenant_dotfile(path.as_deref(), to);
            }
            if json_output {
                crate::render::print_json(
                    &serde_json::json!({"from": source, "to": to, "units_moved": moved,
                                       "copies_unreadable_by_destination": unreadable,
                                       "affected_staged_sets": affected_json(&affected)}),
                );
            } else {
                println!(
                    "{} reassigned from \"{source}\" to \"{to}\"",
                    crate::render::plural(moved as i64, "unit", "units")
                );
                if let Some(note) = &unreadable_note {
                    println!("  {note}");
                }
                for line in affected_lines(&affected)? {
                    println!("  {line}");
                }
            }
        }
        TenantCommands::Delete { name } => {
            // Issue #241: runs `delete_tenant`'s own precondition
            // (no unit `audit` judges: active, tape-only or missing, LC-3)
            // so a dry run refuses exactly what the real delete would
            // refuse, without writing the soft-delete.
            if dry_run {
                crate::tenant::check_deletable(conn, name)?;
                if json_output {
                    crate::render::print_json(&serde_json::json!({"name": name, "dry_run": true}));
                } else {
                    println!("would delete tenant \"{name}\" (DRY RUN — no changes made)");
                }
                return Ok(());
            }
            crate::tenant::delete_tenant(conn, name)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({"name": name, "status": "deleted"}));
            } else {
                println!("tenant \"{name}\" deleted");
            }
        }
    }
    Ok(())
}

/// `tenant add --adopt-key` (issue #424): every refusal is
/// `tenant::plan_adoption`'s, so the dry run refuses exactly what the real
/// add refuses, then stops before writing anything.
fn add_adopting(
    conn: &Connection,
    paths: &TapectlPaths,
    name: &str,
    description: Option<&str>,
    path: &std::path::Path,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let identity = crate::crypto::keys::read_adoptable_identity(path)?;
    let alias = format!("{name}-primary");
    let public = &identity.public_key;
    if dry_run {
        crate::tenant::plan_adoption(conn, paths, name, &identity, None)?;
        if json_output {
            crate::render::print_json(&serde_json::json!({"name": name, "dry_run": true,
                                   "adopted_key": alias, "public_key": public}));
        } else {
            println!(
                "would create tenant \"{name}\" adopting {} as \"{alias}\" ({public}); \
                 nothing would be minted (DRY RUN — no changes made)",
                path.display()
            );
        }
        return Ok(());
    }
    let id =
        crate::tenant::add_tenant_adopting(conn, paths, name, description, false, &identity, None)?;
    if json_output {
        crate::render::print_json(
            &serde_json::json!({"id": id, "name": name, "status": "created",
                               "adopted_key": alias, "public_key": public}),
        );
    } else {
        println!(
            "tenant \"{name}\" created (id={id}) with the adopted key \"{alias}\" ({public}); \
             no key was minted"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LC-3 (#613; item 323): `tenant delete`, and its dry run, refuse while
    /// the tenant has any unit `audit` judges, a tape-only or a missing one
    /// as much as an active one: tape copies made under the tenant's keys
    /// may still exist, and a deleted tenant's keys leave `key list`. The
    /// refusal names `tenant reassign`.
    #[test]
    fn tenant_delete_refuses_while_any_unit_audit_judges_is_left() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
        for status in crate::cli::audit::ACTIVE_TAPE_ONLY_MISSING {
            for dry_run in [true, false] {
                let conn = crate::db::open_memory().unwrap();
                let tid = queries::insert_tenant(&conn, "family", None, false).unwrap();
                queries::insert_unit(&conn, "u1", "u1", tid, None, "/a", "mtime_size", true)
                    .unwrap();
                conn.execute("UPDATE units SET status = ?1", [status])
                    .unwrap();
                let delete = TenantCommands::Delete {
                    name: "family".to_string(),
                };
                let err = run(
                    &conn,
                    &paths,
                    &delete,
                    Globals {
                        dry_run,
                        ..Globals::default()
                    },
                )
                .expect_err("a tenant with a unit is not deleted")
                .to_string();
                assert!(err.contains("tenant reassign"), "{status} {dry_run}: {err}");
                let tenant_status: String = conn
                    .query_row("SELECT status FROM tenants WHERE id = ?1", [tid], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(tenant_status, "active", "{status} {dry_run}");
            }
        }
    }

    /// LC-3's control: a tenant with no unit is deleted, and its dry run
    /// says it would be.
    #[test]
    fn tenant_delete_deletes_a_tenant_with_no_unit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join(".tapectl"));
        let conn = crate::db::open_memory().unwrap();
        let tid = queries::insert_tenant(&conn, "family", None, false).unwrap();
        let delete = TenantCommands::Delete {
            name: "family".to_string(),
        };
        run(
            &conn,
            &paths,
            &delete,
            Globals {
                dry_run: true,
                ..Globals::default()
            },
        )
        .expect("the dry run passes");
        run(&conn, &paths, &delete, Globals::default()).expect("deleted");
        let tenant_status: String = conn
            .query_row("SELECT status FROM tenants WHERE id = ?1", [tid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(tenant_status, "deleted");
    }

    /// `TenantRow`'s own `Serialize` shape (issue: C2 row-listing drift).
    /// Not wired into `tenant list --json`, which already serializes
    /// `db::models::Tenant` directly -- see the doc comment on `TenantRow`.
    #[test]
    fn pin_tenant_rows_json_shape() {
        let rows = vec![
            TenantRow {
                name: "alice".to_string(),
                status: "active".to_string(),
                is_operator: "yes".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                description: "primary".to_string(),
            },
            TenantRow {
                name: "bob".to_string(),
                status: "deleted".to_string(),
                is_operator: String::new(),
                created_at: "2026-02-01T00:00:00Z".to_string(),
                description: String::new(),
            },
        ];
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"created_at":"2026-01-01T00:00:00Z","description":"primary","is_operator":"yes","name":"alice","status":"active"},{"created_at":"2026-02-01T00:00:00Z","description":"","is_operator":"","name":"bob","status":"deleted"}]"#
        );
    }

    /// Issue #243: `tenant reassign` used to log the raw database ids in the
    /// event's `old_value`/`new_value`, so `report events` rendered
    /// `tenant/acme reassign.tenant_id: 3 -> 7` -- unreadable once either
    /// tenant is renamed or deleted, and exactly the shape ADR-0012's
    /// move-event ruling forbids (`location.rs`'s mover logs location NAMES
    /// on both sides, never an id). The event must carry tenant NAMES on
    /// both sides instead.
    #[test]
    fn reassign_logs_tenant_names_not_ids() {
        let conn = crate::db::open_memory().unwrap();
        queries::insert_tenant(&conn, "acme", None, false).unwrap();
        queries::insert_tenant(&conn, "othertenant", None, false).unwrap();
        let paths = TapectlPaths::new(std::path::PathBuf::from("/nonexistent-pm243-test"));

        run(
            &conn,
            &paths,
            &TenantCommands::Reassign {
                source: "acme".to_string(),
                to: "othertenant".to_string(),
            },
            Globals::default(),
        )
        .unwrap();

        let (old_value, new_value): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT old_value, new_value FROM events
                 WHERE entity_type = 'tenant' AND action = 'reassign'
                 ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(old_value.as_deref(), Some("acme"));
        assert_eq!(new_value.as_deref(), Some("othertenant"));
    }

    /// A-4 (#613): a trigger in the test catalog that refuses every audit
    /// row, so a change written apart from its row shows.
    fn refuse_audit_rows(conn: &Connection) {
        conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_the_audit_row BEFORE INSERT ON main.events
             BEGIN SELECT RAISE(ABORT, 'the audit row cannot be written'); END;",
        )
        .unwrap();
    }

    fn allow_audit_rows(conn: &Connection) {
        conn.execute_batch("DROP TRIGGER temp.refuse_the_audit_row")
            .unwrap();
    }

    /// A-4 (#613): the units' move and its audit row are one transaction:
    /// with the row refused, every unit stays with its tenant.
    #[test]
    fn reassign_is_rolled_back_when_its_audit_row_fails() {
        let conn = crate::db::open_memory().unwrap();
        queries::insert_tenant(&conn, "acme", None, false).unwrap();
        queries::insert_tenant(&conn, "othertenant", None, false).unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             SELECT 'u-a4', 'unit-a4', id, 'mtime_size', 1, 'active'
               FROM tenants WHERE name = 'acme'",
            [],
        )
        .unwrap();
        let paths = TapectlPaths::new(std::path::PathBuf::from("/nonexistent-a4-test"));
        let reassign = |conn: &Connection| {
            run(
                conn,
                &paths,
                &TenantCommands::Reassign {
                    source: "acme".to_string(),
                    to: "othertenant".to_string(),
                },
                Globals::default(),
            )
        };
        let owner = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT t.name FROM units u JOIN tenants t ON t.id = u.tenant_id
                  WHERE u.name = 'unit-a4'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        refuse_audit_rows(&conn);
        let err = reassign(&conn).expect_err("the audit row is refused");
        assert!(err.to_string().contains("cannot be written"), "{err}");
        assert_eq!(owner(&conn), "acme", "the move is rolled back");
        allow_audit_rows(&conn);
        reassign(&conn).expect("the control: both are written");
        assert_eq!(owner(&conn), "othertenant");
    }

    /// #383: a reassign rewrites each moved unit's dotfile to name its new
    /// tenant (after #378 the dotfile is not content, so this mints no
    /// version), so the dotfile and the catalog agree afterwards.
    #[test]
    fn reassign_rewrites_the_moved_units_dotfiles() {
        let conn = crate::db::open_memory().unwrap();
        queries::insert_tenant(&conn, "acme", None, false).unwrap();
        queries::insert_tenant(&conn, "othertenant", None, false).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, current_path, status)
             VALUES ('u-1', 'one', (SELECT id FROM tenants WHERE name = 'acme'), ?1, 'active')",
            rusqlite::params![dir],
        )
        .unwrap();
        let path = tmp.path().join(crate::unit::dotfile::UNIT_DOTFILE);
        crate::unit::dotfile::write_dotfile(
            &path,
            &crate::unit::dotfile::UnitDotfile {
                uuid: "u-1".into(),
                name: "one".into(),
                created: "2026-01-01T00:00:00Z".into(),
                tags: vec!["keep".into()],
                tenant: "acme".into(),
                archive_set: None,
                checksum_mode: None,
                compression: Some("gzip".into()),
                compression_level: None,
                slice_size: None,
                warehouse_copies: None,
                copies_at: None,
                exclude_patterns: vec![],
            },
        )
        .unwrap();
        let paths = TapectlPaths::new(std::path::PathBuf::from("/nonexistent-383-test"));

        run(
            &conn,
            &paths,
            &TenantCommands::Reassign {
                source: "acme".to_string(),
                to: "othertenant".to_string(),
            },
            Globals::default(),
        )
        .unwrap();

        let df = crate::unit::dotfile::read_dotfile(&path).unwrap();
        assert_eq!(df.tenant, "othertenant");
        assert_eq!(df.tags, vec!["keep".to_string()], "nothing else changes");
        assert_eq!(df.compression.as_deref(), Some("gzip"));
    }
}
