use std::path::Path;

use clap::Subcommand;
use rusqlite::Connection;
use serde::Serialize;
use tabled::Tabled;

use crate::cli::Globals;
use crate::config::TapectlPaths;
use crate::crypto::keys;
use crate::db::models::EncryptionKey;
use crate::db::{events, queries};
use crate::error::{Result, TapectlError};

#[derive(Subcommand, Debug)]
pub enum KeyCommands {
    /// Generate a key pair for a tenant, or the escrow recipient
    ///
    /// With --escrow, the permanent escrow recipient (ADR-0005) instead of a
    /// tenant's key.
    Generate {
        /// Tenant name (required unless --escrow)
        #[arg(long, required_unless_present = "escrow", conflicts_with = "escrow")]
        tenant: Option<String>,
        /// Key alias, e.g. "primary", "backup", "2026" (unless --escrow)
        #[arg(long, required_unless_present = "escrow", conflicts_with = "escrow")]
        alias: Option<String>,
        /// Key type (not with --escrow)
        ///
        /// --escrow has none to set.
        #[arg(long, default_value = "primary", conflicts_with = "escrow", value_parser = ["primary", "backup"])]
        key_type: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Generate the permanent escrow recipient instead of a tenant key
        ///
        /// ADR-0005. Prints the secret exactly once, for paper transcription
        /// — tapectl never stores it. Refuses if an
        /// escrow identity is already registered; there is only ever one,
        /// for the life of the archive.
        #[arg(long)]
        escrow: bool,
    },

    /// List keys: every tenant's, or one tenant's with --tenant
    List {
        /// List only this tenant's keys
        ///
        /// Without it every tenant's keys are listed, with a Tenant column
        /// (deleted tenants are left out, as `tenant list` leaves them out;
        /// name one to see its keys).
        #[arg(long)]
        tenant: Option<String>,
    },

    /// Export a public key to stdout
    ///
    /// Prints the key and nothing else, one line, ready for a recipients
    /// file. `--json` does not wrap it: stdout is the same with the flag.
    Export {
        /// Key alias
        alias: String,
    },

    /// Rotate a tenant's keys: deactivate the old, generate new ones
    ///
    /// Refuses unless a permanent escrow recipient is registered (ADR-0005);
    /// never deactivates or replaces the escrow key itself.
    Rotate {
        /// Tenant name
        #[arg(long)]
        tenant: String,
    },

    /// Import a public key, or adopt one as the escrow recipient
    ///
    /// A tenant's public key from a file, or with --escrow an existing key
    /// adopted as the permanent escrow recipient (ADR-0005).
    Import {
        /// Tenant name (required unless --escrow)
        #[arg(long, required_unless_present = "escrow", conflicts_with = "escrow")]
        tenant: Option<String>,
        /// Key alias (required unless --escrow or --reactivate)
        ///
        /// Stored as `<tenant>-<alias>`: `--tenant family --alias alice` is
        /// the key `family-alice`.
        #[arg(
            long,
            required_unless_present_any = ["escrow", "reactivate"],
            conflicts_with = "escrow"
        )]
        alias: Option<String>,
        /// Path to the public key file (with --escrow, or an age1pq1… key)
        path: String,
        /// Key type (not with --escrow or --reactivate)
        ///
        /// --escrow and --reactivate have none to set: a reactivated key keeps
        /// the type it was registered with.
        #[arg(long, default_value = "primary", conflicts_with_all = ["escrow", "reactivate"], value_parser = ["primary", "backup"])]
        key_type: String,
        /// Adopt this public key as the permanent escrow recipient
        ///
        /// ADR-0005. Refuses if one is already registered.
        #[arg(long)]
        escrow: bool,
        /// Make this deactivated key a recipient of new writes again
        ///
        /// When the catalog already has it for this tenant, deactivated (as `key
        /// rotate` leaves every key it replaces). The key keeps the alias it
        /// was registered under. Refuses for a key that is active, unknown,
        /// another tenant's, or the escrow identity.
        #[arg(long, conflicts_with = "escrow")]
        reactivate: bool,
    },

    /// Write the Heir Kit: the cover sheet, its catalog and this tapectl
    ///
    /// The printed Heir Kit and the encrypted catalog bundle (ADR-0005,
    /// ADR-0009). Writes eight files: COVER.txt (the plain-text cover sheet —
    /// the artifact with the decades-scale claim), escrow-kit.html (the same
    /// content with an inline QR, for printing), catalog.db.age (the whole
    /// catalog encrypted to the escrow recipient), RESTORE.sh (the restore
    /// script this tapectl writes to every tape), tapectl-VERSION (a copy of
    /// this tapectl program, mode 0755, whose size and sha256 the cover sheet
    /// names, so the kit does not depend on a repository surviving), and
    /// age, age-keygen and age-LICENSE (the pinned age v1.3.2 the tapes need,
    /// static, with its licence).
    ///
    /// The tapes are sealed to post-quantum keys, which only age 1.3 or
    /// later reads, so the kit carries the age v1.3.2 release's own static
    /// age and age-keygen, and refuses any other build: it copies the pair
    /// from --age-dir, or else as `command -v` finds them on PATH, only when
    /// each file's sha256 is the pinned one. --without-age makes the kit
    /// without them (five files), and the cover sheet then names the release
    /// to download.
    ///
    /// A tapectl that is not static runs only where its C library does. With
    /// --static-binary, the release's static build goes in beside it as
    /// tapectl-VERSION-x86_64-linux-musl and the sheet names it first. Without
    /// it, the sheet names that release asset's URL. When this tapectl is
    /// itself static, its copy is the static binary.
    ///
    /// This command stops at the files. Printing them, sealing them into
    /// tamper-evident envelopes and distributing them across at least two
    /// independent failure domains is the operator's part, and the cover
    /// sheet states those requirements. Re-run after each production write
    /// session; `audit` warns when the kit has fallen behind the tapes.
    #[command(after_long_help = "\
Examples:
  # After a write session: the kit again, to print and seal
  tapectl key escrow-kit /mnt/usb/heir-kit
  # Under the service user
  tapectl-op key escrow-kit /srv/archive_meta/heir-kit
  # With the release's static build, downloaded and checked against SHA256SUMS
  tapectl key escrow-kit /mnt/usb/heir-kit --static-binary ./tapectl-VERSION-x86_64-linux-musl
  # With age v1.3.2 from its unpacked release tarball (the age directory in it)
  tapectl key escrow-kit /mnt/usb/heir-kit --age-dir ./age
  # Without age: the cover sheet names the release to download
  tapectl key escrow-kit /mnt/usb/heir-kit --without-age")]
    EscrowKit {
        /// Directory to write the kit into (created if absent, mode 0700)
        #[arg(value_name = "DIR")]
        dir: String,
        /// The release's static tapectl, to put in the kit beside this one
        ///
        /// The tapectl-VERSION-x86_64-linux-musl asset of this version's
        /// GitHub release. It must be a static x86_64 program whose
        /// --version is this tapectl's; the kit copies it in under that name
        /// (mode 0755) and the cover sheet names it first, with its size and
        /// sha256. Not copied when this tapectl is itself static.
        #[arg(long, value_name = "FILE")]
        static_binary: Option<std::path::PathBuf>,
        /// The directory holding the pinned age and age-keygen to carry
        ///
        /// The age directory that age v1.3.2's linux-amd64 release tarball
        /// unpacks to. Each file's sha256 must be the pinned one; the kit
        /// copies both in (mode 0755) with the release's LICENSE as
        /// age-LICENSE, and the cover sheet names them. Without this flag
        /// the kit takes them from PATH.
        #[arg(long, value_name = "DIR", conflicts_with = "without_age")]
        age_dir: Option<std::path::PathBuf>,
        /// Make the kit without age
        ///
        /// The kit then holds no age, age-keygen or age-LICENSE, and the
        /// cover sheet says so and names the age release to download, by its
        /// URL and sha256: the tapes need age 1.3 or later. An earlier kit's
        /// age, age-keygen and age-LICENSE in DIR are removed (only those),
        /// so the folder holds what its sheet says.
        #[arg(long)]
        without_age: bool,
    },
}

/// Table-only: `key list --json` serializes `db::models::EncryptionKey`
/// (already `Serialize`, and richer than this display row -- it carries
/// `id`/`tenant_id`/`public_key` and the untruncated fingerprint that
/// `KeyRow` reformats for the table) through [`key_list_json`], so there is
/// no hand-rolled JSON derived from `KeyRow` to keep in sync. The `Serialize`
/// derive and its pin below exist for structural parity with the other ten
/// row structs; nothing in `run()` calls it. Both renderings take the Type
/// from [`displayed_key_type`], never from the stored column alone.
#[derive(Tabled, Serialize)]
struct KeyRow {
    #[tabled(rename = "Alias")]
    alias: String,
    #[tabled(rename = "Type")]
    key_type: String,
    #[tabled(rename = "Active")]
    is_active: String,
    #[tabled(rename = "Escrow")]
    escrow: String,
    #[tabled(rename = "Fingerprint")]
    fingerprint: String,
    #[tabled(rename = "Created")]
    created_at: String,
}

pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    command: &KeyCommands,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        KeyCommands::Generate {
            tenant,
            alias,
            key_type,
            description,
            escrow,
        } => {
            // Issue #241: the interesting output — the fingerprint — does
            // not exist until real key material is generated, so a preview
            // could either lie by omission or do the generation anyway.
            // `--escrow` additionally mints the one-and-only escrow
            // identity and prints its secret exactly once; there is no
            // safe rehearsal of that.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "key generate",
                    "the fingerprint a real run reports does not exist until the keypair is \
                     actually generated, and generating one to preview it would not be a dry \
                     run.",
                ));
            }
            if *escrow {
                generate_escrow_key(conn, paths, description.as_deref(), json_output)?;
            } else {
                let (tenant, alias) = require_tenant_and_alias(tenant, alias)?;
                crate::naming::validate_key_alias(alias)?;

                let t = crate::tenant::require_active_tenant(conn, tenant)?;
                let kp = keys::generate_and_save(&paths.keys_dir, tenant, alias)?;

                let full_alias = format!("{tenant}-{alias}");
                // Q69: a refused row (an alias the catalog already holds, a
                // busy catalog) must not leave the secret key file behind: the
                // retry would be refused for the orphan.
                let registered = register_key(
                    conn,
                    t.id,
                    &full_alias,
                    &kp,
                    key_type,
                    description.as_deref(),
                );
                if let Err(e) = registered {
                    let (pub_path, key_path) = keys::key_paths(&paths.keys_dir, tenant, alias);
                    let _ = std::fs::remove_file(key_path);
                    let _ = std::fs::remove_file(pub_path);
                    return Err(e);
                }

                if json_output {
                    crate::render::print_json(&serde_json::json!({
                        "alias": full_alias,
                        "fingerprint": kp.fingerprint,
                        "public_key": kp.public_key,
                    }));
                } else {
                    println!("key \"{full_alias}\" generated");
                    println!("  public:  {}", kp.public_key);
                    println!(
                        "  files:   {}/{tenant}-{alias}.age.{{pub,key}}",
                        paths.keys_dir.display(),
                    );
                }
            }
        }
        KeyCommands::List { tenant: None } => {
            // ADR-0012 item 210 (OQ21): every tenant's keys, with a Tenant
            // column; JSON rows carry `tenant`, as they do with --tenant.
            let mut listed: Vec<(String, EncryptionKey)> = Vec::new();
            for t in queries::list_tenants(conn, false)? {
                for k in queries::list_keys_for_tenant(conn, t.id)? {
                    listed.push((t.name.clone(), k));
                }
            }
            if json_output {
                crate::render::print_json(&serde_json::json!(key_list_json(&listed)));
            } else if listed.is_empty() {
                println!("no keys found");
            } else {
                println!("{}", every_tenants_keys_table(&listed));
            }
        }
        KeyCommands::List {
            tenant: Some(tenant),
        } => {
            let t = crate::tenant::require_tenant(conn, tenant)?;
            let key_list = queries::list_keys_for_tenant(conn, t.id)?;
            if json_output {
                let listed: Vec<(String, EncryptionKey)> =
                    key_list.into_iter().map(|k| (t.name.clone(), k)).collect();
                crate::render::print_json(&serde_json::json!(key_list_json(&listed)));
            } else if key_list.is_empty() {
                println!("no keys found for tenant \"{tenant}\"");
            } else {
                let rows: Vec<KeyRow> = key_list
                    .into_iter()
                    .map(|k| KeyRow {
                        key_type: displayed_key_type(&k).to_string(),
                        alias: k.alias,
                        is_active: if k.is_active {
                            "yes".into()
                        } else {
                            "no".into()
                        },
                        escrow: if k.is_escrow {
                            "ESCROW (ADR-0005)".into()
                        } else {
                            String::new()
                        },
                        fingerprint: truncate_fingerprint(&k.fingerprint),
                        created_at: crate::render::table_time(&k.created_at),
                    })
                    .collect();
                // Item 212: borderless, aligned, one header case.
                println!(
                    "{}",
                    crate::render::table(
                        &[
                            "alias",
                            "type",
                            "active",
                            "escrow",
                            "fingerprint",
                            "created"
                        ],
                        rows.into_iter()
                            .map(|r| vec![
                                r.alias,
                                r.key_type,
                                r.is_active,
                                r.escrow,
                                r.fingerprint,
                                r.created_at
                            ])
                            .collect(),
                    )
                );
            }
        }
        KeyCommands::Export { alias } => {
            let key = queries::get_key_by_alias(conn, alias)?
                .ok_or_else(|| TapectlError::KeyNotFound(alias.clone()))?;
            println!("{}", key.public_key);
        }
        KeyCommands::Rotate { tenant } => {
            // Issue #241: same reasoning as `key generate` — the new
            // fingerprints do not exist until the new keypairs are
            // actually generated and saved to disk.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "key rotate",
                    "the new keys' fingerprints do not exist until they are actually \
                     generated and saved to disk.",
                ));
            }
            // ADR-0005: escrow presence is a precondition for rotation — a
            // rotated tenant key with no escrow recipient in its future
            // encryptions would defeat the whole point of having one.
            if queries::escrow_public_key(conn)?.is_none() {
                return Err(TapectlError::Other(
                    "key rotate refuses: no escrow recipient is registered (ADR-0005) — run \
                     `tapectl key generate --escrow` (or `key import --escrow`) before \
                     rotating any keys"
                        .into(),
                ));
            }

            let t = crate::tenant::require_active_tenant(conn, tenant)?;

            // Serial suffix keeps every rotation's aliases (and key filenames)
            // unique, so a repeat rotation never hits KeyAlreadyExists. That
            // collision was the H13 bug: it failed *after* the deactivation had
            // already committed, stranding the tenant with zero active keys.
            // The key count only grows (rotation deactivates, never deletes),
            // but the key FILES are written before the rows: a rotation that
            // failed after its files (its transaction busy, the backup's write
            // refused) left `<tenant>-rotated-*-N` with no rows, and a count
            // alone would pick that N for ever (T3). So the serial is the
            // first from the count that no key file and no alias already uses.
            let mut seq: i64 = conn.query_row(
                "SELECT COUNT(*) FROM encryption_keys WHERE tenant_id = ?1",
                rusqlite::params![t.id],
                |r| r.get(0),
            )?;
            while rotation_serial_taken(conn, &paths.keys_dir, tenant, seq)? {
                seq += 1;
            }
            let p_suffix = format!("rotated-primary-{seq}");
            let b_suffix = format!("rotated-backup-{seq}");
            let p_alias = format!("{tenant}-{p_suffix}");
            let b_alias = format!("{tenant}-{b_suffix}");

            // Generate the key files first (filesystem side effects live outside
            // the DB transaction; the unique suffixes guarantee no collision).
            let primary = keys::generate_and_save(&paths.keys_dir, tenant, &p_suffix)?;
            let backup = keys::generate_and_save(&paths.keys_dir, tenant, &b_suffix)?;

            // ADR-0012 item 365 (Q20, review 15 B6-3): the staged sets still
            // encrypted to the keys this rotation retires, read before they
            // are retired. Named, never refused: a write puts them on tape as
            // staged.
            // Read in the rotation's own transaction (C-3): a staging that
            // begins meanwhile is in it, or begins after it, with the new
            // keys. A failure anywhere rolls the whole rotation back rather
            // than leaving the tenant keyless.
            let tx = crate::db::busy::immediate_tx(conn)?;
            let retiring: Vec<String> = tx
                .prepare(
                    "SELECT public_key FROM encryption_keys
                     WHERE tenant_id = ?1 AND is_active = 1 AND is_escrow = 0",
                )?
                .query_map(rusqlite::params![t.id], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            let affected = crate::policy::tenancy::staged_sets_sealed_to(&tx, &retiring)?;

            // is_escrow = 0 exempts the escrow row from rotation (ADR-0005):
            // without it, rotating the OPERATOR tenant would deactivate the
            // escrow key too, since its own row's tenant_id is the
            // operator's (see queries::get_active_keys_for_tenant's doc).
            let deactivated: usize = tx.execute(
                "UPDATE encryption_keys SET is_active = 0
                 WHERE tenant_id = ?1 AND is_active = 1 AND is_escrow = 0",
                rusqlite::params![t.id],
            )?;
            let p_id = queries::insert_key(
                &tx,
                t.id,
                &p_alias,
                &primary.fingerprint,
                &primary.public_key,
                "primary",
                None,
                queries::PrivateHalf::OnThisHost,
            )?;
            events::log_created(&tx, "encryption_key", p_id, &p_alias, Some(t.id))?;
            let b_id = queries::insert_key(
                &tx,
                t.id,
                &b_alias,
                &backup.fingerprint,
                &backup.public_key,
                "backup",
                None,
                queries::PrivateHalf::OnThisHost,
            )?;
            events::log_created(&tx, "encryption_key", b_id, &b_alias, Some(t.id))?;
            tx.commit()?;

            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "tenant": tenant, "deactivated": deactivated,
                    "new_primary": p_alias, "new_backup": b_alias,
                    "affected_staged_sets":
                        crate::policy::tenancy::staged_sets_json(&affected),
                }));
            } else {
                println!("rotated keys for \"{tenant}\": {deactivated} deactivated, 2 new keys generated");
                for line in crate::policy::tenancy::staged_sets_lines(
                    conn,
                    &affected,
                    "encrypted to the keys just retired",
                )? {
                    println!("  {line}");
                }
            }
        }
        KeyCommands::Import {
            tenant,
            alias,
            path,
            key_type,
            escrow,
            reactivate,
        } => {
            if *escrow {
                // Issue #241: same reasoning as `key generate --escrow` —
                // registering the one-and-only escrow identity is
                // singular and irreversible; refuse rather than rehearse.
                if dry_run {
                    return Err(crate::cli::refuse_dry_run(
                        "key import --escrow",
                        "registering the escrow identity is a singular, irreversible action \
                         (ADR-0005) — there is only ever one, for the life of the archive.",
                    ));
                }
                import_escrow_key(conn, paths, path, json_output)?;
            } else {
                // `--reactivate` finds the key by its public key and keeps
                // the alias it already has, so `--alias` is optional there.
                let (tenant, alias) = if *reactivate {
                    let tenant = tenant.as_deref().ok_or_else(|| {
                        TapectlError::Other("--tenant is required (or pass --escrow)".into())
                    })?;
                    (tenant, alias.as_deref())
                } else {
                    let (tenant, alias) = require_tenant_and_alias(tenant, alias)?;
                    crate::naming::validate_key_alias(alias)?;
                    (tenant, Some(alias))
                };

                let t = crate::tenant::require_active_tenant(conn, tenant)?;
                let pub_key = keys::read_public_key(Path::new(path))?;
                // S-4 (#613): parsed here with the encrypt path's own parser
                // (`crypto::recipient::parse_write_recipient`, which
                // `staging::build_encryptor` calls), before anything is
                // planned, so import refuses, by name, exactly what no
                // encryption could use (the dry run and `--reactivate` refuse
                // it too). The prefix alone stored a mistyped key that every
                // later refusal named no key for. Post-quantum only (ADR-0012
                // items 336 and 337): an X25519 key is refused as one.
                crate::crypto::recipient::parse_write_recipient(
                    &pub_key,
                    &format!("the key in {path}"),
                )?;
                let fingerprint = pub_key.clone();
                let full_alias = alias.map(|a| format!("{tenant}-{a}"));

                // Issue #241: importing only reads a public key already
                // given to us, so a faithful preview costs nothing extra —
                // `plan_import` makes every check a real run makes, then
                // the dry run stops short of the insert/update and file write.
                let full_alias = match plan_import(
                    conn,
                    &t,
                    full_alias.as_deref(),
                    &fingerprint,
                    *reactivate,
                )? {
                    ImportPlan::Insert(full_alias) => full_alias,
                    ImportPlan::Reactivate(existing) => {
                        return reactivate_imported_key(
                            conn, paths, &t, &existing, &pub_key, globals,
                        );
                    }
                };
                if dry_run {
                    if json_output {
                        crate::render::print_json(
                            &serde_json::json!({"alias": full_alias, "fingerprint": fingerprint,
                                               "dry_run": true}),
                        );
                    } else {
                        println!("would import key \"{full_alias}\" (DRY RUN — no changes made)");
                    }
                    return Ok(());
                }

                // Item 356 Q77: the row, its event and the `.pub` copy stand or
                // fall together; a failed `.pub` write leaves no catalog row
                // (the retry would be refused for the alias).
                let tx = crate::db::busy::immediate_tx(conn)?;
                let key_id = queries::insert_key(
                    &tx,
                    t.id,
                    &full_alias,
                    &fingerprint,
                    &pub_key,
                    key_type,
                    None,
                    queries::PrivateHalf::Elsewhere,
                )?;
                events::log_created(&tx, "encryption_key", key_id, &full_alias, Some(t.id))?;

                // Save a copy of the public key
                let pub_path = paths.keys_dir.join(format!("{full_alias}.age.pub"));
                keys::save_public_key(&pub_path, &pub_key)?;
                tx.commit()?;

                if json_output {
                    crate::render::print_json(&serde_json::json!({
                        "alias": full_alias,
                        "fingerprint": fingerprint,
                    }));
                } else {
                    println!("key \"{full_alias}\" imported");
                }
            }
        }

        KeyCommands::EscrowKit {
            dir: out,
            static_binary,
            age_dir,
            without_age,
        } => {
            // Issue #241: building a real preview would mean reading and
            // summarising the whole catalog (the same work `generate`
            // does to build `catalog.db.age`) for no benefit over just
            // running it — this writes only local files, never a tape.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "key escrow-kit",
                    "a preview would have to read and summarise the whole catalog, which is \
                     most of the command's own work.",
                ));
            }
            // Item 336: the pinned age, from --age-dir, or as `command -v`
            // finds it on this process's PATH, or none.
            let path_var = std::env::var_os("PATH");
            let age = match (age_dir, without_age) {
                (_, true) => crate::crypto::heir_age::AgeSource::Without,
                (Some(dir), false) => crate::crypto::heir_age::AgeSource::Dir(dir),
                (None, false) => crate::crypto::heir_age::AgeSource::Path(path_var.as_deref()),
            };
            let report = crate::crypto::escrow_kit::generate(
                conn,
                paths,
                std::path::Path::new(out),
                static_binary.as_deref(),
                age,
            )?;
            if json_output {
                crate::render::print_json(&escrow_kit_json(&report));
            } else {
                for line in escrow_kit_lines(&report) {
                    println!("{line}");
                }
            }
        }
    }
    Ok(())
}

/// The key's row and its `created` event, in one transaction: a refused
/// event leaves no row without its history (review 15, wave 1's residual).
fn register_key(
    conn: &Connection,
    tenant_id: i64,
    full_alias: &str,
    kp: &keys::GeneratedKeypair,
    key_type: &str,
    description: Option<&str>,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let key_id = queries::insert_key(
        &tx,
        tenant_id,
        full_alias,
        &kp.fingerprint,
        &kp.public_key,
        key_type,
        description,
        queries::PrivateHalf::OnThisHost,
    )?;
    events::log_created(&tx, "encryption_key", key_id, full_alias, Some(tenant_id))?;
    tx.commit()?;
    Ok(())
}

/// Whether `key rotate`'s serial `seq` is already used for `tenant`: a key
/// file of either half of its pair in `keys_dir`, or a catalog alias (T3).
fn rotation_serial_taken(
    conn: &Connection,
    keys_dir: &Path,
    tenant: &str,
    seq: i64,
) -> Result<bool> {
    for half in ["primary", "backup"] {
        let short = format!("rotated-{half}-{seq}");
        let (pub_path, key_path) = keys::key_paths(keys_dir, tenant, &short);
        if pub_path.exists()
            || key_path.exists()
            || queries::get_key_by_alias(conn, &format!("{tenant}-{short}"))?.is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `key escrow-kit --json`'s object: each file the kit holds, with what the
/// command reports of it.
fn escrow_kit_json(report: &crate::crypto::escrow_kit::KitReport) -> serde_json::Value {
    serde_json::json!({
        "out_dir": report.out_dir,
        "cover_txt": report.cover_txt,
        "html": report.html,
        "catalog_age": report.catalog_age,
        "restore_sh": report.restore_sh,
        "restore_sh_sha256": report.restore_sh_sha256,
        "restore_sh_bytes": report.restore_sh_bytes,
        "tapectl_copy": report.tapectl_copy,
        "tapectl_sha256": report.tapectl_sha256,
        "tapectl_bytes": report.tapectl_bytes,
        "program_is_static": report.program_is_static,
        "static_copy": report.static_copy.as_ref().map(|c| serde_json::json!({
            "path": c.path,
            "sha256": c.sha256,
            "bytes": c.bytes,
        })),
        "static_url": report.static_url,
        "age_copy": report.age_copy.as_ref().map(|c| serde_json::json!({
            "tag": c.tag,
            "age": kit_file_json(&c.age),
            "age_keygen": kit_file_json(&c.age_keygen),
            "license": kit_file_json(&c.license),
        })),
        "age_removed": report.age_removed,
        "programs_removed": report.programs_removed,
        "other_files": report.other_files,
        "static_dropped": report.static_dropped.as_ref().map(|d| serde_json::json!({
            "path": d.path,
            "reason": d.reason,
        })),
        "folder_mode_was": report.folder_mode_was.map(|m| format!("{m:04o}")),
        "not_executable": report.not_executable,
        "age_release": report.age_release.as_ref().map(|r| serde_json::json!({
            "tag": r.tag,
            "tarball_url": r.tarball_url,
            "tarball_sha256": r.tarball_sha256,
        })),
        "catalog_bytes": report.catalog_bytes,
        "sealed_volumes": report.sealed_volumes,
        "escrow_public_key": report.escrow_public_key,
    })
}

fn kit_file_json(f: &crate::crypto::heir_age::KitFile) -> serde_json::Value {
    serde_json::json!({
        "path": f.path,
        "sha256": f.sha256,
        "bytes": f.bytes,
    })
}

/// The file names of `paths`, for a line that lists them.
fn file_names(paths: &[std::path::PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect()
}

/// `key escrow-kit`'s listing: each file the kit holds, then what only the
/// operator can do. Separate from the printing so a test pins it.
fn escrow_kit_lines(report: &crate::crypto::escrow_kit::KitReport) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!("heir kit written to {}", report.out_dir.display()));
    lines.push("  COVER.txt        the printable cover sheet (print this)".to_string());
    lines.push(
        "  escrow-kit.html  same content with a QR, for a browser's print dialog".to_string(),
    );
    lines.push(format!(
        "  catalog.db.age   encrypted catalog, {}, covering {}",
        crate::progress::format_bytes(report.catalog_bytes),
        crate::render::plural(report.sealed_volumes, "sealed volume", "sealed volumes")
    ));
    // Item 317: the kit's RESTORE.sh, as the cover sheet names it.
    lines.push(format!(
        "  RESTORE.sh       this build's restore script, as file 2 of every tape it writes, \
         {}, sha256 {} (named on the sheet)",
        crate::progress::format_bytes(report.restore_sh_bytes),
        report.restore_sh_sha256
    ));
    lines.push(format!(
        "  {:<16} the program that made this kit, {}, sha256 {} (named on the sheet)",
        report
            .tapectl_copy
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        crate::progress::format_bytes(report.tapectl_bytes),
        report.tapectl_sha256
    ));
    // #486: where the heir's static tapectl is.
    if let Some(c) = &report.static_copy {
        lines.push(format!(
            "  {} the release's static build, to try first on a different Linux, {}, sha256 {} (named on the sheet)",
            c.path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            crate::progress::format_bytes(c.bytes),
            c.sha256
        ));
    } else if report.program_is_static {
        lines.push(format!(
            "  this tapectl is static, so its copy is the static binary: it runs on any Linux on {} machines",
            std::env::consts::ARCH
        ));
    }
    // Item 336: the pinned age the tapes need, or where the sheet says to
    // get it.
    if let Some(c) = &report.age_copy {
        lines.push(format!(
            "  age              age {}, static, for the heir, {}, sha256 {} (named on the sheet)",
            c.tag,
            crate::progress::format_bytes(c.age.bytes),
            c.age.sha256
        ));
        lines.push(format!(
            "  age-keygen       age-keygen {}, static, {}, sha256 {} (named on the sheet)",
            c.tag,
            crate::progress::format_bytes(c.age_keygen.bytes),
            c.age_keygen.sha256
        ));
        lines.push(
            "  age-LICENSE      age's licence (BSD 3-Clause), which goes with every copy"
                .to_string(),
        );
    }
    if let Some(url) = &report.static_url {
        lines.push(format!(
            "note: this tapectl is not static; the sheet names the release's static build, {url}. \
             To put it in the kit, download it, check it against that release's SHA256SUMS, \
             and run this again with --static-binary FILE"
        ));
    }
    if let Some(r) = &report.age_release {
        lines.push(format!(
            "note: this kit carries no age (--without-age), and the tapes need age 1.3 or later; \
             the sheet names the release to download, age {}: {} (sha256 {}). To put it in the \
             kit, unpack that tarball and run this again with --age-dir and its age directory, \
             or with that age first on PATH",
            r.tag, r.tarball_url, r.tarball_sha256
        ));
    }
    if !report.age_removed.is_empty() {
        let names = file_names(&report.age_removed);
        lines.push(format!(
            "note: removed an earlier kit's {} from {}: this kit carries no age, so its folder \
             holds none",
            names.join(", "),
            report.out_dir.display()
        ));
    }
    // UX-4 (item 339): what the kit removed, and what it left.
    if !report.programs_removed.is_empty() {
        lines.push(format!(
            "note: removed {} from {}: tapectl programs an earlier kit left, which this \
             kit's sheet does not name",
            file_names(&report.programs_removed).join(", "),
            report.out_dir.display()
        ));
    }
    // KIT-3 (item 341): an earlier kit's static build that failed its check.
    if let Some(d) = &report.static_dropped {
        lines.push(format!(
            "note: removed {} from {}: an earlier kit's static build, which failed the check \
             a --static-binary is held to: {}",
            file_names(std::slice::from_ref(&d.path)).join(""),
            report.out_dir.display(),
            d.reason
        ));
    }
    // KIT-1 (item 341): an existing folder made 0700.
    if let Some(was) = report.folder_mode_was {
        lines.push(format!(
            "note: {} was mode {was:04o}; the kit made it 0700, as it makes every kit's \
             folder: it holds custody documents",
            report.out_dir.display()
        ));
    }
    if !report.other_files.is_empty() {
        lines.push(format!(
            "note: {} also holds {}, which this kit did not write and its sheet does not \
             name; left as they are",
            report.out_dir.display(),
            file_names(&report.other_files).join(", ")
        ));
    }
    // HEIR-2 (item 339): the medium kept no execute bit. Once, naming
    // every program it dropped.
    if !report.not_executable.is_empty() {
        lines.push(format!(
            "warning: {} in {} will not run as a program: the medium did not keep the 0755 \
             it was given, as a FAT or exFAT stick does not keep the execute bit. The sheet \
             tells the heir to copy the kit's folder to a disk and chmod 755 its programs \
             there, or to run `bash RESTORE.sh`",
            file_names(&report.not_executable).join(", "),
            report.out_dir.display()
        ));
    }
    lines.push(String::new());
    // ADR-0005 puts the custody requirements on the printed sheet,
    // but the operator is standing here now — and the kit has no
    // value at all until these three things happen.
    // The kit prints only the escrow PUBLIC key; the secret was
    // shown once by `init` and is stored nowhere (ADR-0005), so
    // the sheet has a box for it and this list must name that
    // step or the printed kit opens nothing (issue #341).
    lines.push("still to do, and only you can do it:".to_string());
    lines.push("  1. print COVER.txt (or the HTML page)".to_string());
    lines.push(
        "  2. copy the escrow SECRET (AGE-SECRET-KEY-PQ-1..., shown once by `tapectl init`)"
            .to_string(),
    );
    lines.push(
        "     by hand into the box marked WRITE IT HERE -- the kit prints only the".to_string(),
    );
    lines.push("     public half, and without the secret the sheet opens nothing".to_string());
    lines.push("  3. seal it in a tamper-evident envelope".to_string());
    lines.push("  4. store copies in at least TWO independent failure domains".to_string());
    lines
}

/// `key generate --escrow`: mint the permanent escrow identity (ADR-0005).
///
/// The secret half exists only in a local variable long enough to be printed
/// once — it is never written to the database, a config file, a key file on
/// disk, or a log/trace call. Only the public half is persisted: a DB row
/// (`is_escrow=1`, `is_active=1`) and a `.age.pub` file, for parity with how
/// ordinary keys are stored (the public key is not sensitive).
/// A freshly created escrow recipient (ADR-0005): the generated identity plus
/// the alias it was registered under. The SECRET half lives only in
/// `keypair.secret_key` and is stored NOWHERE on disk — the caller must hand it
/// to the operator via [`print_escrow_secret_warning`] and then drop it.
pub struct CreatedEscrow {
    pub keypair: keys::GeneratedKeypair,
    pub alias: String,
}

/// Generate and register the permanent escrow recipient (ADR-0005): a new
/// keypair whose PUBLIC half is saved to the database and `keys/`, and whose
/// SECRET half is returned to the caller and never written to disk. Refuses if
/// one is already registered (there is only ever one). Shared by
/// `key generate --escrow` and `tapectl init` (issue #115 / CTO 2026-09-10) so
/// the two cannot drift in what they store.
pub fn create_escrow_recipient(
    conn: &Connection,
    paths: &TapectlPaths,
    description: Option<&str>,
) -> Result<CreatedEscrow> {
    // Review 15 #38 (B6-1): the row, its event and the `.pub` commit
    // together (as item 354 Q65 and 356 Q77 do for tenant add and key
    // import). A failure after the row used to leave an escrow registered
    // whose secret was never shown, and every retry refused.
    let tx = crate::db::busy::immediate_tx(conn)?;
    let conn: &Connection = &tx;
    if queries::escrow_key_exists(conn)? {
        return Err(escrow_already_registered_error());
    }
    let operator = queries::get_operator_tenant(conn)?.ok_or_else(|| {
        TapectlError::Other("no operator tenant — run `tapectl init` first".into())
    })?;

    // In-memory only (crypto::keys::generate_keypair never touches disk) —
    // deliberately NOT keys::generate_and_save, which would write the secret
    // to a key file.
    let kp = keys::generate_keypair();

    let full_alias = format!("{}-escrow", operator.name);
    let desc = description
        .map(str::to_string)
        .unwrap_or_else(|| "Permanent escrow recipient (ADR-0005)".to_string());
    let key_id = queries::insert_escrow_key(
        conn,
        operator.id,
        &full_alias,
        &kp.fingerprint,
        &kp.public_key,
        Some(&desc),
    )?;
    events::log_created(
        conn,
        "encryption_key",
        key_id,
        &full_alias,
        Some(operator.id),
    )?;

    let pub_path = paths.keys_dir.join(format!("{full_alias}.age.pub"));
    keys::save_public_key(&pub_path, &kp.public_key)?;
    commit_escrow(tx, &pub_path)?;

    Ok(CreatedEscrow {
        keypair: kp,
        alias: full_alias,
    })
}

fn generate_escrow_key(
    conn: &Connection,
    paths: &TapectlPaths,
    description: Option<&str>,
    json_output: bool,
) -> Result<()> {
    let created = create_escrow_recipient(conn, paths, description)?;

    print_escrow_secret_warning(&created.keypair.public_key, &created.keypair.secret_key);

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "alias": created.alias,
            "escrow": true,
            "public_key": created.keypair.public_key,
        }));
    } else {
        // UX-7: the public key once, here, not in the warning on stderr.
        println!(
            "escrow key \"{}\" created: {}",
            created.alias, created.keypair.public_key
        );
        println!(
            "  FINGERPRINT {}",
            crate::crypto::escrow_kit::fingerprint(&created.keypair.public_key)
        );
    }
    Ok(())
}

/// Adopt an existing public key as the permanent escrow recipient (ADR-0005),
/// under the same refuse-if-exists rule as `key generate --escrow`. `value`
/// may be a literal `age1pq1...` string or a path to a file containing one
/// (`crypto::keys::read_or_parse_public_key`). Returns the public key it
/// registered. Shared by `key import --escrow` and `tapectl init
/// --escrow-public-key` (issue #139) so the two adoption paths cannot drift
/// in what they store.
pub fn adopt_escrow_recipient(
    conn: &Connection,
    paths: &TapectlPaths,
    value: &str,
) -> Result<String> {
    // Review 15 #38 (B6-1): one transaction, as `create_escrow_recipient`.
    let tx = crate::db::busy::immediate_tx(conn)?;
    let conn: &Connection = &tx;
    if queries::escrow_key_exists(conn)? {
        return Err(escrow_already_registered_error());
    }
    let operator = queries::get_operator_tenant(conn)?.ok_or_else(|| {
        TapectlError::Other("no operator tenant — run `tapectl init` first".into())
    })?;
    let pub_key = keys::read_or_parse_public_key(value)?;
    // #424: the reverse of adoption's escrow refusal. A public key already
    // in the catalog is a tenant's key; if its secret was adopted, that
    // secret sits in keys/ on this machine, where ADR-0005 says the escrow
    // secret never is. Named here rather than left to the UNIQUE constraint.
    if let Some(existing) = queries::get_key_by_fingerprint(conn, &pub_key)? {
        let owner = queries::get_tenant_by_id(conn, existing.tenant_id)?
            .map(|t| t.name)
            .unwrap_or_else(|| format!("#{}", existing.tenant_id));
        return Err(TapectlError::Other(format!(
            "escrow refuses: public key {} is already registered as \"{}\", a key of \
             tenant \"{owner}\" — a tenant key cannot also be the escrow identity, whose \
             secret is never kept on this machine (ADR-0005)",
            crate::crypto::recipient::shorten(&pub_key),
            existing.alias
        )));
    }

    let full_alias = format!("{}-escrow", operator.name);
    let key_id = queries::insert_escrow_key(
        conn,
        operator.id,
        &full_alias,
        &pub_key,
        &pub_key,
        Some("Permanent escrow recipient (ADR-0005), imported"),
    )?;
    events::log_created(
        conn,
        "encryption_key",
        key_id,
        &full_alias,
        Some(operator.id),
    )?;

    let pub_path = paths.keys_dir.join(format!("{full_alias}.age.pub"));
    keys::save_public_key(&pub_path, &pub_key)?;
    commit_escrow(tx, &pub_path)?;

    Ok(pub_key)
}

/// Commit an escrow registration whose `.pub` is already written; a commit
/// that fails takes the `.pub` with it, so nothing is left half-registered
/// (review 15 #38, B6-1). An error before this drops the transaction, which
/// rolls the row and its event back.
fn commit_escrow(tx: rusqlite::Transaction<'_>, pub_path: &std::path::Path) -> Result<()> {
    if let Err(e) = tx.commit() {
        let _ = std::fs::remove_file(pub_path);
        return Err(e.into());
    }
    Ok(())
}

/// `key import --escrow <pubkey>`: adopt an existing public key as the
/// permanent escrow recipient, under the same refuse-if-exists rule as
/// `key generate --escrow`. `value` may be a literal `age1pq1...` string or a
/// path to a file containing one (`crypto::keys::read_or_parse_public_key`).
fn import_escrow_key(
    conn: &Connection,
    paths: &TapectlPaths,
    value: &str,
    json_output: bool,
) -> Result<()> {
    let pub_key = adopt_escrow_recipient(conn, paths, value)?;

    // `adopt_escrow_recipient` above already resolved the operator tenant
    // (and would have failed if it were missing), so this can't actually be
    // absent here — it exists only to recompute the alias for this command's
    // own output, since `adopt_escrow_recipient`'s return is just the public
    // key. Same error as `adopt_escrow_recipient` itself, not a panic: there
    // is no reason to add a new panic path in library code for a lookup this
    // cheap to re-fail gracefully instead.
    let operator = queries::get_operator_tenant(conn)?.ok_or_else(|| {
        TapectlError::Other("no operator tenant — run `tapectl init` first".into())
    })?;
    let full_alias = format!("{}-escrow", operator.name);

    if json_output {
        crate::render::print_json(&serde_json::json!({
            "alias": full_alias,
            "escrow": true,
            "public_key": pub_key,
        }));
    } else {
        println!("escrow recipient \"{full_alias}\" registered (ADR-0005)");
        println!("  public: {pub_key}");
    }
    Ok(())
}

/// What `key import` will do with a public key, decided from the catalog
/// before anything is written (issue #350).
enum ImportPlan {
    /// A key the catalog does not have: insert it under this full alias.
    Insert(String),
    /// A deactivated key of this tenant, and `--reactivate` was given.
    Reactivate(crate::db::models::EncryptionKey),
}

/// Decide `key import`'s action, or refuse in words (issue #350).
///
/// `encryption_keys.fingerprint` and `.alias` are both UNIQUE, and a public
/// key the catalog already has used to reach the INSERT and come back as
/// `UNIQUE constraint failed: encryption_keys.fingerprint`. The common way
/// to get there is re-adding a recipient `key rotate` deactivated — rotation
/// deactivates every ordinary key of the tenant, including one whose secret
/// only someone else holds — and there was no way back. Every case now says
/// which key the public key already is and in what state; the way back is
/// `--reactivate`, explicit, for this tenant's own deactivated key only.
fn plan_import(
    conn: &Connection,
    tenant: &crate::db::models::Tenant,
    full_alias: Option<&str>,
    fingerprint: &str,
    reactivate: bool,
) -> Result<ImportPlan> {
    let Some(existing) = queries::get_key_by_fingerprint(conn, fingerprint)? else {
        if reactivate {
            return Err(TapectlError::Other(
                "key import --reactivate refuses: this public key is not in the catalog, so \
                 there is nothing to reactivate — drop --reactivate (and give --alias) to \
                 import it as a new key"
                    .into(),
            ));
        }
        let full_alias = full_alias
            .ok_or_else(|| TapectlError::Other("--alias is required (or pass --escrow)".into()))?;
        if queries::get_key_by_alias(conn, full_alias)?.is_some() {
            return Err(TapectlError::KeyAlreadyExists(full_alias.to_string()));
        }
        return Ok(ImportPlan::Insert(full_alias.to_string()));
    };

    let alias = &existing.alias;
    if existing.is_escrow {
        return Err(TapectlError::Other(format!(
            "key import refuses: this public key is the escrow identity \"{alias}\" \
             (ADR-0005) — it is already a recipient of every write, and it is never \
             imported, deactivated or reactivated as a tenant key"
        )));
    }
    let state = if existing.is_active {
        "active"
    } else {
        "deactivated"
    };
    if existing.tenant_id != tenant.id {
        let owner = queries::get_tenant_by_id(conn, existing.tenant_id)?
            .map(|t| t.name)
            .unwrap_or_else(|| format!("#{}", existing.tenant_id));
        return Err(TapectlError::Other(format!(
            "key import refuses: this public key is already in the catalog as \"{alias}\", a \
             key of tenant \"{owner}\" ({state}) — a key belongs to one tenant, so it cannot \
             also be imported for \"{}\"",
            tenant.name
        )));
    }
    if existing.is_active {
        let nothing = if reactivate {
            "nothing to reactivate"
        } else {
            "nothing to import"
        };
        return Err(TapectlError::Other(format!(
            "key import refuses: this public key is already in the catalog as \"{alias}\" \
             (tenant \"{}\", active) — {nothing}",
            tenant.name
        )));
    }
    if !reactivate {
        return Err(TapectlError::Other(format!(
            "key import refuses: this public key is already in the catalog as \"{alias}\" \
             (tenant \"{}\", deactivated — `key rotate` deactivates the keys it replaces). \
             To make it a recipient of new writes again, re-run with --reactivate.",
            tenant.name
        )));
    }
    if let Some(given) = full_alias {
        if given != alias {
            return Err(TapectlError::Other(format!(
                "key import --reactivate refuses: this public key is registered as \"{alias}\", \
                 not \"{given}\" — reactivation keeps the alias a key was registered under; \
                 drop --alias, or pass the one it has"
            )));
        }
    }
    Ok(ImportPlan::Reactivate(existing))
}

/// Carry out `key import --reactivate` on a key [`plan_import`] cleared:
/// flip it active and record the change on the audit trail, atomically, then
/// report it — or, under `--dry-run`, only report what would happen. The
/// public-key file is rewritten only if it has gone missing: it is public,
/// and nothing else about the key changes.
fn reactivate_imported_key(
    conn: &Connection,
    paths: &TapectlPaths,
    tenant: &crate::db::models::Tenant,
    existing: &crate::db::models::EncryptionKey,
    pub_key: &str,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let alias = &existing.alias;
    if dry_run {
        if json_output {
            crate::render::print_json(
                &serde_json::json!({"alias": alias, "fingerprint": existing.fingerprint,
                                   "reactivated": true, "dry_run": true}),
            );
        } else {
            println!("would reactivate key \"{alias}\" (DRY RUN — no changes made)");
        }
        return Ok(());
    }

    let tx = conn.unchecked_transaction()?;
    if queries::reactivate_key(&tx, existing.id)? != 1 {
        return Err(TapectlError::Other(format!(
            "key \"{alias}\" changed while being reactivated — run `key list` and try again"
        )));
    }
    events::log_field_change(
        &tx,
        "encryption_key",
        existing.id,
        alias,
        "reactivated",
        "is_active",
        Some("0"),
        "1",
        Some(existing.tenant_id),
    )?;
    tx.commit()?;

    let pub_path = paths.keys_dir.join(format!("{alias}.age.pub"));
    if !pub_path.exists() {
        keys::save_public_key(&pub_path, pub_key)?;
    }

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"alias": alias, "fingerprint": existing.fingerprint,
                               "reactivated": true}),
        );
    } else {
        println!(
            "key \"{alias}\" reactivated: a recipient of new writes for tenant \"{}\" again",
            tenant.name
        );
    }
    Ok(())
}

/// Resolve `--tenant`/`--alias` for a non-escrow `Generate`/`Import`, with a
/// consistent error if either is missing. clap's `required_unless_present`
/// enforces this at the CLI-parse level in the common case, but both fields
/// are still `Option<String>` here (they're genuinely optional when
/// `--escrow` is set), so this runtime check is still load-bearing, not
/// redundant. Extracted since `Generate` and `Import`'s non-escrow arms
/// repeated this identical pair of checks verbatim (T6 review finding #3).
fn require_tenant_and_alias<'a>(
    tenant: &'a Option<String>,
    alias: &'a Option<String>,
) -> Result<(&'a str, &'a str)> {
    let tenant = tenant
        .as_deref()
        .ok_or_else(|| TapectlError::Other("--tenant is required (or pass --escrow)".into()))?;
    let alias = alias
        .as_deref()
        .ok_or_else(|| TapectlError::Other("--alias is required (or pass --escrow)".into()))?;
    Ok((tenant, alias))
}

fn escrow_already_registered_error() -> TapectlError {
    TapectlError::Other(
        "an escrow recipient is already registered — ADR-0005 permits exactly one \
         permanent escrow identity for the life of the archive, and no command replaces \
         an escrow identity (ADR-0005)"
            .into(),
    )
}

/// Print the escrow secret exactly once, framed so it cannot be missed or
/// skimmed past. Per ADR-0005 this is the ONLY time the secret is ever
/// shown: tapectl never persists it anywhere (not the database, not a
/// config file, not a key file on disk, not a log or trace line).
/// Print the once-only escrow-secret transcription ceremony (ADR-0005) to
/// STDERR — it is a human safety warning, never machine data, so `--json`
/// callers (`key generate --escrow --json`, `tapectl init --json`) keep a
/// clean, parseable stdout.
pub fn print_escrow_secret_warning(public_key: &str, secret_key: &str) {
    for line in escrow_secret_warning_lines(public_key, secret_key) {
        eprintln!("{line}");
    }
}

/// The lines of [`print_escrow_secret_warning`] (UX-7, ADR-0012 item 339):
/// the secret grouped as the Heir Kit's box groups it
/// ([`crate::crypto::escrow_kit::secret_rows`]), and in place of the
/// public key, which the command prints once on stdout, its FINGERPRINT as
/// the sheet prints it, with the command that checks a paper copy against
/// it.
pub fn escrow_secret_warning_lines(public_key: &str, secret_key: &str) -> Vec<String> {
    let rule = "=".repeat(80);
    let mut lines = vec![
        String::new(),
        rule.clone(),
        "  ESCROW IDENTITY GENERATED -- THIS SECRET IS SHOWN EXACTLY ONCE, RIGHT NOW".into(),
        rule.clone(),
        String::new(),
        "  tapectl does NOT store this secret anywhere: not in the database, not in".into(),
        "  a config file, not in any file on this machine. Close this terminal without".into(),
        "  transcribing it and it is gone forever -- the escrow recipient becomes".into(),
        "  useless for every future encryption it was meant to protect.".into(),
        String::new(),
        "  Per ADR-0005: copy the secret below onto paper NOW. Store that paper in at".into(),
        "  least two independent physical locations. Verify the transcription".into(),
        "  character-by-character before doing anything else.".into(),
        String::new(),
        "  SECRET -- transcribe it, one character a cell, as the Heir Kit's box has it:".into(),
        String::new(),
    ];
    lines.extend(
        crate::crypto::escrow_kit::secret_rows(secret_key)
            .into_iter()
            .map(|r| format!("    {r}")),
    );
    lines.extend([
        String::new(),
        "  FINGERPRINT of its public key (the Heir Kit prints the same):".into(),
        String::new(),
        format!("    {}", crate::crypto::escrow_kit::fingerprint(public_key)),
        String::new(),
        // KEY-1 (item 341): age-keygen reads the secret on stdin, so the
        // check never puts it in a file (`rm` does not scrub, and a backup
        // may take it first).
        "  Check the paper copy without putting it in a file: run (age 1.3 or later)".into(),
        String::new(),
        format!("    {}", crate::crypto::heir_age::paper_check_command()),
        String::new(),
        "  type the secret from the paper, without the spaces, press Enter, then".into(),
        "  Ctrl-D. It must print this FINGERPRINT.".into(),
        String::new(),
        rule,
        String::new(),
    ]);
    lines
}

/// The Type `key list` shows for a key (issue #350): `escrow` for the
/// permanent escrow recipient (ADR-0005), the stored `key_type` otherwise.
///
/// The escrow row's stored `key_type` is `'primary'` — not a choice, a
/// constraint: migration 001's `CHECK(key_type IN ('primary','backup'))`
/// has no room for `'escrow'`, and migration 003 added `is_escrow` without
/// rebuilding the table to widen it. Printed verbatim, that made the one key
/// that is a recipient of every tape look like an ordinary tenant primary.
/// `is_escrow` is the fact; this is where it reaches the operator.
pub(crate) fn displayed_key_type(k: &EncryptionKey) -> &str {
    if k.is_escrow {
        "escrow"
    } else {
        &k.key_type
    }
}

/// `key list --json`: every `EncryptionKey` field as stored, except
/// `key_type`, which says `escrow` on the escrow row ([`displayed_key_type`])
/// — the same label the table shows. `is_escrow` stays alongside it.
/// `key list --json`: each key as `EncryptionKey` serializes it, with the
/// displayed Type and the name of the tenant it belongs to (OQ21; with or
/// without --tenant, one shape). The tenant is named, not numbered (OQ5:
/// no `tenant_id`), and `created_at` is RFC 3339 with `Z` (item 212).
pub(crate) fn key_list_json(keys: &[(String, EncryptionKey)]) -> serde_json::Value {
    let mut doc = serde_json::Value::Array(
        keys.iter()
            .map(|(tenant, k)| {
                let mut v = serde_json::to_value(k).expect("EncryptionKey serializes");
                v["key_type"] = serde_json::json!(displayed_key_type(k));
                v["tenant"] = serde_json::json!(tenant);
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("tenant_id");
                }
                v
            })
            .collect(),
    );
    crate::render::json_times(&mut doc);
    doc
}

/// `key list` without --tenant: every tenant's keys, the tenant first.
fn every_tenants_keys_table(keys: &[(String, EncryptionKey)]) -> String {
    let rows = keys
        .iter()
        .map(|(tenant, k)| {
            vec![
                tenant.clone(),
                k.alias.clone(),
                displayed_key_type(k).to_string(),
                if k.is_active { "yes" } else { "no" }.to_string(),
                if k.is_escrow {
                    "ESCROW (ADR-0005)".to_string()
                } else {
                    String::new()
                },
                truncate_fingerprint(&k.fingerprint),
                crate::render::table_time(&k.created_at),
            ]
        })
        .collect();
    crate::render::table(
        &[
            "tenant",
            "alias",
            "type",
            "active",
            "escrow",
            "fingerprint",
            "created",
        ],
        rows,
    )
}

pub(crate) fn truncate_fingerprint(fp: &str) -> String {
    if fp.chars().count() > 24 {
        format!("{}...", fp.chars().take(24).collect::<String>())
    } else {
        fp.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kit as `escrow_kit::generate` reports one, for the listing's tests.
    fn kit_report() -> crate::crypto::escrow_kit::KitReport {
        let dir = std::path::PathBuf::from("/home/op/heir-kit");
        crate::crypto::escrow_kit::KitReport {
            out_dir: dir.clone(),
            cover_txt: dir.join("COVER.txt"),
            html: dir.join("escrow-kit.html"),
            catalog_age: dir.join("catalog.db.age"),
            restore_sh: dir.join("RESTORE.sh"),
            restore_sh_sha256: "5e".repeat(32),
            restore_sh_bytes: 123_456,
            tapectl_copy: dir.join("tapectl-2.1.0"),
            tapectl_sha256: "f5".repeat(32),
            tapectl_bytes: 93_847_552,
            program_is_static: false,
            static_copy: None,
            static_url: None,
            age_copy: None,
            age_release: None,
            age_removed: Vec::new(),
            programs_removed: Vec::new(),
            other_files: Vec::new(),
            static_dropped: None,
            folder_mode_was: None,
            not_executable: Vec::new(),
            catalog_bytes: 795_136,
            escrow_public_key: "age1escrow".to_string(),
            sealed_volumes: 1,
        }
    }

    /// The kit's RESTORE.sh (item 317) is listed with the other files, its
    /// size and sha256 as the cover sheet names them, and the `--json`
    /// object names it in the shape the program's copy has.
    #[test]
    fn the_kit_listing_and_its_json_name_the_kits_restore_sh() {
        let report = kit_report();
        let lines = escrow_kit_lines(&report);
        let line = lines
            .iter()
            .find(|l| l.trim_start().starts_with("RESTORE.sh "))
            .unwrap_or_else(|| panic!("RESTORE.sh is listed: {lines:#?}"));
        assert!(line.contains(&"5e".repeat(32)), "{line}");
        assert!(line.contains("120.6 KiB"), "{line}");
        assert!(line.contains("(named on the sheet)"), "{line}");
        // In the files' column, as the others are.
        let column = |l: &str| l.len() - l.trim_start().len();
        assert_eq!(column(line), column(&lines[1]), "{lines:#?}");
        let after = line.find("RESTORE.sh").unwrap() + "RESTORE.sh".len();
        let cover = &lines[1];
        let cover_after = cover.find("COVER.txt").unwrap() + "COVER.txt".len();
        assert_eq!(
            after + line[after..].len() - line[after..].trim_start().len(),
            cover_after + cover[cover_after..].len() - cover[cover_after..].trim_start().len(),
            "the description starts in the same column: {lines:#?}"
        );

        let json = escrow_kit_json(&report);
        assert_eq!(json["restore_sh"], "/home/op/heir-kit/RESTORE.sh");
        assert_eq!(json["restore_sh_sha256"], "5e".repeat(32));
        assert_eq!(json["restore_sh_bytes"], 123_456);
        // The copy of the program keeps its keys.
        assert_eq!(json["tapectl_bytes"], 93_847_552);
    }

    /// Item 336: `--age-dir` and `--without-age` cannot be given together;
    /// each alone parses.
    #[test]
    fn age_dir_and_without_age_conflict() {
        use clap::Parser;
        let parse = |extra: &[&str]| {
            let mut argv = vec!["tapectl", "key", "escrow-kit", "/tmp/kit"];
            argv.extend_from_slice(extra);
            crate::cli::Cli::try_parse_from(argv)
        };
        let Err(err) = parse(&["--age-dir", "./age", "--without-age"]) else {
            panic!("refused by clap");
        };
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{err}"
        );
        assert!(parse(&["--age-dir", "./age"]).is_ok());
        assert!(parse(&["--without-age"]).is_ok());
        assert!(parse(&[]).is_ok());
    }

    /// Item 336: the listing names the age the kit carries, with size and
    /// sha256, and `--json` carries each of the three files; a kit without
    /// age gets a `note:` naming the release's tarball URL and sha256.
    #[test]
    fn the_kit_listing_names_the_age_it_carries_or_the_release() {
        use crate::crypto::heir_age::{AgeCopy, KitFile, HEIR_AGE};
        let mut report = kit_report();
        let file = |name: &str, sha: &str, bytes: u64| KitFile {
            path: report.out_dir.join(name),
            sha256: sha.to_string(),
            bytes,
        };
        report.age_copy = Some(AgeCopy {
            tag: "v1.3.2".into(),
            age: file("age", HEIR_AGE.age_sha256, HEIR_AGE.age_bytes),
            age_keygen: file("age-keygen", HEIR_AGE.keygen_sha256, HEIR_AGE.keygen_bytes),
            license: file("age-LICENSE", HEIR_AGE.license_sha256, 2975),
        });
        let lines = escrow_kit_lines(&report);
        let find = |name: &str| {
            lines
                .iter()
                .find(|l| l.trim_start().starts_with(&format!("{name} ")))
                .unwrap_or_else(|| panic!("{name} is listed: {lines:#?}"))
                .clone()
        };
        let age = find("age");
        assert!(
            age.contains(HEIR_AGE.age_sha256) && age.contains("6.7 MiB"),
            "{age}"
        );
        assert!(find("age-keygen").contains(HEIR_AGE.keygen_sha256));
        assert!(find("age-LICENSE").contains("BSD 3-Clause"));
        assert!(
            !lines.iter().any(|l| l.contains("carries no age")),
            "{lines:#?}"
        );
        let json = escrow_kit_json(&report);
        assert_eq!(json["age_copy"]["age"]["sha256"], HEIR_AGE.age_sha256);
        assert_eq!(
            json["age_copy"]["age_keygen"]["bytes"],
            HEIR_AGE.keygen_bytes
        );
        assert_eq!(
            json["age_copy"]["license"]["path"],
            "/home/op/heir-kit/age-LICENSE"
        );
        assert!(json["age_release"].is_null());

        report.age_copy = None;
        report.age_release = Some(crate::crypto::escrow_kit::AgeRelease {
            tag: "v1.3.2".into(),
            tarball_url: HEIR_AGE.tarball_url.into(),
            tarball_sha256: HEIR_AGE.tarball_sha256.into(),
        });
        let lines = escrow_kit_lines(&report);
        let note = lines
            .iter()
            .find(|l| l.starts_with("note: this kit carries no age"))
            .unwrap_or_else(|| panic!("a note: {lines:#?}"));
        for needle in [
            "the tapes need age 1.3 or later",
            HEIR_AGE.tarball_url,
            HEIR_AGE.tarball_sha256,
            "--age-dir",
        ] {
            assert!(note.contains(needle), "{needle:?}: {note}");
        }
        assert!(!lines.iter().any(|l| l.trim_start().starts_with("age ")));
        assert!(!lines.iter().any(|l| l.contains("removed an earlier kit's")));
        report.age_removed = vec![
            report.out_dir.join("age"),
            report.out_dir.join("age-LICENSE"),
        ];
        let lines = escrow_kit_lines(&report);
        assert!(
            lines.iter().any(|l| l
                == "note: removed an earlier kit's age, age-LICENSE from /home/op/heir-kit: \
                    this kit carries no age, so its folder holds none"),
            "{lines:#?}"
        );
        let json = escrow_kit_json(&report);
        assert_eq!(json["age_removed"][1], "/home/op/heir-kit/age-LICENSE");
        assert!(json["age_copy"].is_null());
        assert_eq!(
            json["age_release"]["tarball_sha256"],
            HEIR_AGE.tarball_sha256
        );
    }

    /// UX-8 (item 339): the refusal says what is so, that no command
    /// replaces it, not that replacing it is "a deliberate, separate act".
    #[test]
    fn the_escrow_refusal_says_no_command_replaces_it() {
        let msg = escrow_already_registered_error().to_string();
        assert!(
            msg.contains("no command replaces an escrow identity (ADR-0005)"),
            "{msg}"
        );
        assert!(!msg.contains("deliberate"), "{msg}");
    }

    /// UX-7 (item 339): the minted secret is grouped as the kit's box, the
    /// public key is not in the warning (the command prints it once on
    /// stdout), and its FINGERPRINT and the check that matches a paper copy
    /// to it are.
    #[test]
    fn the_escrow_warning_groups_the_secret_and_names_the_check() {
        let kp = crate::crypto::keys::generate_keypair();
        let lines = escrow_secret_warning_lines(&kp.public_key, &kp.secret_key);
        let text = lines.join("\n");
        assert!(!text.contains(&kp.public_key), "the key is on stdout only");
        assert!(!text.contains(&kp.secret_key), "grouped, never whole");
        let at = lines
            .iter()
            .position(|l| l.trim_start().starts_with("AGE-SECRET-KEY-PQ-1 "))
            .expect("the first row");
        let rows: String = lines[at..at + 3]
            .concat()
            .chars()
            .filter(|c| *c != ' ')
            .collect();
        assert_eq!(rows, kp.secret_key);
        assert!(
            text.contains(&crate::crypto::escrow_kit::fingerprint(&kp.public_key)),
            "{text}"
        );
        // KEY-1 (item 341): the check reads the secret typed on stdin; the
        // box never asks for it in a file.
        // The packaged program's path, on a host that has the package.
        let check = crate::crypto::heir_age::paper_check_command();
        assert!(text.contains(&format!("    {check}\n")), "{text}");
        assert!(text.contains("press Enter, then\n  Ctrl-D"), "{text}");
        assert!(!text.contains("escrow.key"), "{text}");
        assert!(!text.contains("line of a file"), "{text}");
        assert!(text.contains("without putting it in a file"), "{text}");
        // The harnesses take the secret with `tr -d ' \n' | grep -oE
        // 'AGE-SECRET-KEY-PQ-1[A-Z0-9]{58}'`: exactly one match, the secret.
        let squeezed: String = text.chars().filter(|c| *c != ' ' && *c != '\n').collect();
        let found: Vec<&str> = squeezed
            .match_indices("AGE-SECRET-KEY-PQ-1")
            .filter_map(|(i, p)| {
                let tail = squeezed.get(i + p.len()..i + p.len() + 58)?;
                tail.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    .then(|| &squeezed[i..i + p.len() + 58])
            })
            .collect();
        assert_eq!(found, [kp.secret_key.as_str()]);
    }

    /// UX-4 (item 339): the programs an earlier kit left that this one
    /// removed are printed by name, and any other file is named and left.
    #[test]
    fn the_listing_names_what_the_kit_removed_and_what_it_left() {
        let mut report = kit_report();
        let quiet = escrow_kit_lines(&report);
        assert!(!quiet.iter().any(|l| l.contains("earlier kit left")));
        assert!(!quiet.iter().any(|l| l.contains("also holds")));
        report.programs_removed = vec![
            report.out_dir.join("tapectl-1.9.2"),
            report.out_dir.join("tapectl-1.9.2-x86_64-linux-musl"),
        ];
        report.other_files = vec![report.out_dir.join("RECOVERY-old.txt")];
        let lines = escrow_kit_lines(&report);
        assert!(
            lines.iter().any(|l| l
                == "note: removed tapectl-1.9.2, tapectl-1.9.2-x86_64-linux-musl from \
                    /home/op/heir-kit: tapectl programs an earlier kit left, which this kit's \
                    sheet does not name"),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l
                == "note: /home/op/heir-kit also holds RECOVERY-old.txt, which this kit did \
                    not write and its sheet does not name; left as they are"),
            "{lines:#?}"
        );
        let json = escrow_kit_json(&report);
        assert_eq!(
            json["programs_removed"][0],
            "/home/op/heir-kit/tapectl-1.9.2"
        );
        assert_eq!(json["other_files"][0], "/home/op/heir-kit/RECOVERY-old.txt");
    }

    /// KIT-3 and KIT-1 (item 341): a static build dropped for failing its
    /// check is named with the check's words, and an existing folder made
    /// 0700 is named with its mode before; neither, no line.
    #[test]
    fn the_listing_names_a_dropped_static_build_and_a_folder_mode_change() {
        let mut report = kit_report();
        let quiet = escrow_kit_lines(&report);
        assert!(!quiet.iter().any(|l| l.contains("failed the check")));
        assert!(!quiet.iter().any(|l| l.contains("made it 0700")));
        report.static_dropped = Some(crate::crypto::escrow_kit::StaticDropped {
            path: report.out_dir.join("tapectl-2.1.0-x86_64-linux-musl"),
            reason: "it does not open a catalog (SIGILL)".into(),
        });
        report.folder_mode_was = Some(0o755);
        let lines = escrow_kit_lines(&report);
        assert!(
            lines.iter().any(|l| l
                == "note: removed tapectl-2.1.0-x86_64-linux-musl from /home/op/heir-kit: an \
                    earlier kit's static build, which failed the check a --static-binary is \
                    held to: it does not open a catalog (SIGILL)"),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l
                == "note: /home/op/heir-kit was mode 0755; the kit made it 0700, as it makes \
                    every kit's folder: it holds custody documents"),
            "{lines:#?}"
        );
        let json = escrow_kit_json(&report);
        assert_eq!(
            json["static_dropped"]["path"],
            "/home/op/heir-kit/tapectl-2.1.0-x86_64-linux-musl"
        );
        assert_eq!(json["folder_mode_was"], "0755");
    }

    /// HEIR-2 (item 339): programs whose execute bits the medium dropped
    /// are named once, with what the sheet tells the heir; none, no line.
    #[test]
    fn the_listing_warns_once_when_the_medium_keeps_no_execute_bit() {
        let mut report = kit_report();
        assert!(!escrow_kit_lines(&report)
            .iter()
            .any(|l| l.starts_with("warning:")));
        report.not_executable = vec![
            report.out_dir.join("RESTORE.sh"),
            report.out_dir.join("tapectl-2.1.0"),
        ];
        let lines = escrow_kit_lines(&report);
        let warnings: Vec<&String> = lines.iter().filter(|l| l.starts_with("warning:")).collect();
        assert_eq!(warnings.len(), 1, "{lines:#?}");
        for needle in [
            "RESTORE.sh, tapectl-2.1.0 in /home/op/heir-kit",
            "did not keep the 0755",
            "FAT or exFAT",
            "chmod 755",
            "bash RESTORE.sh",
        ] {
            assert!(warnings[0].contains(needle), "{needle:?}: {}", warnings[0]);
        }
        assert_eq!(
            escrow_kit_json(&report)["not_executable"][0],
            "/home/op/heir-kit/RESTORE.sh"
        );
    }

    /// `KeyRow`'s own `Serialize` shape (issue: C2 row-listing drift). Not
    /// wired into `key list --json`, which already serializes
    /// `db::models::EncryptionKey` directly -- see the doc comment on
    /// `KeyRow`.
    #[test]
    fn pin_key_rows_json_shape() {
        let rows = vec![
            KeyRow {
                alias: "tenantA-primary".to_string(),
                key_type: "primary".to_string(),
                is_active: "yes".to_string(),
                escrow: String::new(),
                fingerprint: "AB12...".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            KeyRow {
                alias: "operator-escrow".to_string(),
                key_type: "escrow".to_string(),
                is_active: "no".to_string(),
                escrow: "ESCROW (ADR-0005)".to_string(),
                fingerprint: "CD34...".to_string(),
                created_at: "2026-02-01T00:00:00Z".to_string(),
            },
        ];
        let value = serde_json::to_value(&rows).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"alias":"tenantA-primary","created_at":"2026-01-01T00:00:00Z","escrow":"","fingerprint":"AB12...","is_active":"yes","key_type":"primary"},{"alias":"operator-escrow","created_at":"2026-02-01T00:00:00Z","escrow":"ESCROW (ADR-0005)","fingerprint":"CD34...","is_active":"no","key_type":"escrow"}]"#
        );
    }

    /// Item 356 Q77 (U6): `key import` whose `.pub` copy cannot be written
    /// leaves no catalog row, so the same import can be retried.
    #[test]
    fn a_failed_pub_write_leaves_no_imported_key_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open_memory().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        let offered = tmp.path().join("offered.pub");
        std::fs::write(
            &offered,
            format!("{}\n", crate::crypto::keys::generate_keypair().public_key),
        )
        .unwrap();
        // A directory where the copy goes: the write fails even as root.
        std::fs::create_dir(paths.keys_dir.join("alice-extra.age.pub")).unwrap();
        let import = KeyCommands::Import {
            tenant: Some("alice".to_string()),
            alias: Some("extra".to_string()),
            path: offered.to_string_lossy().to_string(),
            key_type: "primary".to_string(),
            escrow: false,
            reactivate: false,
        };
        run(&conn, &paths, &import, Globals::default()).expect_err("the copy cannot be written");
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM encryption_keys WHERE alias = 'alice-extra'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "a failed import left its row behind");
        std::fs::remove_dir(paths.keys_dir.join("alice-extra.age.pub")).unwrap();
        run(&conn, &paths, &import, Globals::default()).expect("the retry succeeds");
    }

    /// Review 15 #38 residual: a plain `key generate` writes its row and its
    /// `created` event in one transaction, so an event that fails leaves no
    /// row behind (and, Q69, no key files).
    #[test]
    fn key_generate_writes_its_row_and_event_together() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open_memory().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER no_key_events BEFORE INSERT ON events
               WHEN NEW.entity_type = 'encryption_key'
             BEGIN SELECT RAISE(ABORT, 'events refused'); END;",
        )
        .unwrap();
        let generate = KeyCommands::Generate {
            tenant: Some("alice".to_string()),
            alias: Some("extra".to_string()),
            key_type: "primary".to_string(),
            description: None,
            escrow: false,
        };
        let err = run(&conn, &paths, &generate, Globals::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("events refused"), "{err}");
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM encryption_keys WHERE alias = 'alice-extra'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "the row went with its event");
        assert!(!paths.keys_dir.join("alice-extra.age.key").exists());
    }

    /// T3 (review round 1, ADR-0012 item 347 Q14): a rotation that wrote
    /// its key files and then failed (its transaction busy, the backup's
    /// write refused) leaves `<tenant>-rotated-*-N` files with no rows. The
    /// next rotation takes the first serial no file uses, so it is not
    /// refused for ever with "key already exists". The orphans are left as
    /// they were. And `generate_and_save`'s refusal names the file in the
    /// way.
    #[test]
    fn t3_a_rotation_after_a_failed_one_skips_its_orphaned_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open_memory().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        let escrow = KeyCommands::Generate {
            tenant: None,
            alias: None,
            key_type: "primary".to_string(),
            description: None,
            escrow: true,
        };
        run(&conn, &paths, &escrow, Globals::default()).unwrap();
        // What a failed rotation at serial 2 (alice has two rows) left.
        let orphan =
            crate::crypto::keys::generate_and_save(&paths.keys_dir, "alice", "rotated-primary-2")
                .unwrap();
        crate::crypto::keys::generate_and_save(&paths.keys_dir, "alice", "rotated-backup-2")
            .unwrap();

        let again =
            crate::crypto::keys::generate_and_save(&paths.keys_dir, "alice", "rotated-primary-2")
                .map(|_| ())
                .unwrap_err()
                .to_string();
        assert!(
            again.contains("alice-rotated-primary-2")
                && again.contains(&*paths.keys_dir.to_string_lossy()),
            "names the file in the way: {again}"
        );

        let rotate = KeyCommands::Rotate {
            tenant: "alice".to_string(),
        };
        run(&conn, &paths, &rotate, Globals::default()).unwrap();
        let active: Vec<String> = conn
            .prepare(
                "SELECT k.alias FROM encryption_keys k JOIN tenants t ON t.id = k.tenant_id
                  WHERE t.name = 'alice' AND k.is_active = 1 ORDER BY k.alias",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            active,
            ["alice-rotated-backup-3", "alice-rotated-primary-3"],
            "the first serial no file uses"
        );
        let left = crate::crypto::keys::read_public_key(
            &paths.keys_dir.join("alice-rotated-primary-2.age.pub"),
        )
        .unwrap();
        assert_eq!(left, orphan.public_key, "the orphan is left as it was");
    }

    /// Review 15 #38 (B6-1): a `.pub` that cannot be written leaves no
    /// escrow row behind (its secret was never shown), so a retry is not
    /// refused as "already registered" and succeeds.
    #[test]
    fn a_failed_escrow_registration_leaves_nothing_and_can_be_retried() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open_memory().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        let pub_path = paths.keys_dir.join("op-escrow.age.pub");
        std::fs::create_dir_all(pub_path.join("in-the-way")).unwrap();
        assert!(create_escrow_recipient(&conn, &paths, None).is_err());
        assert!(
            !queries::escrow_key_exists(&conn).unwrap(),
            "no escrow row may outlive a registration that failed"
        );
        std::fs::remove_dir_all(&pub_path).unwrap();
        let created =
            create_escrow_recipient(&conn, &paths, None).expect("the retry registers the escrow");
        assert!(queries::escrow_key_exists(&conn).unwrap());
        assert_eq!(
            crate::crypto::keys::read_public_key(&pub_path).unwrap(),
            created.keypair.public_key
        );
    }

    /// #424, the reverse order of adoption's escrow refusal: a public key
    /// that is already a tenant's (adopted, so its secret is in keys/) is
    /// refused as the escrow identity by name, and nothing is registered.
    #[test]
    fn a_tenant_key_is_refused_as_the_escrow_identity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = TapectlPaths::new(tmp.path().join("h"));
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open_memory().unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        let alice_pub: String = {
            crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
            queries::get_key_by_alias(&conn, "alice-primary")
                .unwrap()
                .unwrap()
                .public_key
        };
        let msg = adopt_escrow_recipient(&conn, &paths, &alice_pub)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("\"alice-primary\""), "{msg}");
        assert!(msg.contains("ADR-0005"), "{msg}");
        assert!(!queries::escrow_key_exists(&conn).unwrap());
        assert!(!paths.keys_dir.join("op-escrow.age.pub").exists());
    }
}
