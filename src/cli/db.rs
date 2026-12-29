//! `tapectl db` command bodies (issue #112).
//!
//! These lived inlined in `main.rs`. That mattered beyond tidiness: the crate
//! is a dual lib+bin target with `main.rs` as a thin wrapper precisely because
//! integration tests import `tapectl::` and CANNOT reach anything defined in
//! the binary — so logic inlined there was logic no integration test could
//! exercise. `db stats`' raw SQL was a concrete example.
//!
//! Process exit stays in `main.rs` where it belongs: this returns the exit
//! code `db fsck` computed and lets the binary decide to act on it.

use std::path::Path;

use rusqlite::Connection;

use crate::cli::{DbCommands, Globals};
use crate::config::TapectlPaths;
use crate::error::Result;

/// Run a `db` subcommand. Returns the process exit code the caller should
/// honour — non-zero only for `fsck`, whose whole point is that it must not
/// report success when it found real problems (issue #45/H10).
pub fn run(
    conn: &Connection,
    paths: &TapectlPaths,
    command: &DbCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let mut exit_code = crate::error::EXIT_SUCCESS;
    match command {
        DbCommands::Backup {
            path: to,
            include_keys,
            keep,
        } => {
            // ADR-0012 item 365 (Q14, review 15 B9-1): `--keep` prunes the
            // dated copies of a directory, so a file PATH is refused before
            // anything is written.
            if keep.is_some() && !std::path::Path::new(to).is_dir() {
                return Err(crate::error::TapectlError::Other(format!(
                    "db backup refuses: --keep needs a directory, where backups get dated \
                     names and the older ones can be counted; {to} is not one. Nothing was \
                     written"
                )));
            }
            // Issue #247: `db_backup` itself checks `dry_run` FIRST, before
            // either `Connection::open` call — so on the dry path it copies
            // nothing and returns what it would do, printed here as a
            // preview, never as the success lines below.
            //
            // Issue #350: the success line names WHERE the private keys went
            // (`<dest minus extension>.keys/`, e.g. `tapectl.db` →
            // `tapectl.keys/`) — "database and keys backed up to <dest>"
            // left the operator to guess where the secret half of the
            // backup was, and it was not at <dest>.
            //
            // Issue #310: and it says how much it copied — the journals are
            // never pruned, and what their growth costs is this copy's time.
            //
            // ADR-0012 item 210 (OQ20): PATH may be a directory, where the
            // backup gets a dated name, so every line names the file the
            // report says was written, never the argument.
            let to_dir = to.as_str();
            let backup = crate::db::maintenance::db_backup(paths, to, *include_keys, dry_run)?;
            if let (crate::db::maintenance::Backup::Previewed { file, .. }, Some(n)) =
                (&backup, keep)
            {
                let would =
                    crate::db::maintenance::prune_backups(Path::new(to), file, *n as usize, true)?
                        .removed;
                if !json_output {
                    print_pruned(*n, &would, true);
                }
            }
            if let crate::db::maintenance::Backup::Previewed { file, keys_dir } = &backup {
                let dest = file.display().to_string();
                if json_output {
                    crate::render::print_json(&serde_json::json!({
                        "backup": dest, "keys_included": include_keys,
                        "keys_dir": keys_dir, "dry_run": true,
                    }));
                } else if let Some(keys_dir) = keys_dir {
                    println!(
                        "would back up database to {dest} and private keys to {}/ (DRY RUN — no \
                         changes made)",
                        keys_dir.display()
                    );
                } else if *include_keys {
                    println!(
                        "would back up database to {dest} (DRY RUN — no changes made; there is \
                         no key directory at {} to copy)",
                        paths.keys_dir.display()
                    );
                } else {
                    println!(
                        "would back up database to {dest} (DRY RUN — no changes made; private \
                         keys not included — pass --include-keys to copy them)"
                    );
                }
            }
            if let crate::db::maintenance::Backup::Copied(report) = backup {
                let check = report.check();
                if let Some(why) = &report.check_failure {
                    eprintln!(
                        "error: the backup at {} fails its integrity check ({why}); the file is \
                         kept, and is not to be relied on",
                        report.file.display()
                    );
                    exit_code = crate::error::EXIT_ERROR;
                }
                let size = crate::util::format_bytes_binary(report.db_bytes as i64);
                let to = report.file.display();
                if json_output {
                    crate::render::print_json(
                        &serde_json::json!({"backup": to.to_string(), "keys_included": include_keys,
                                           "keys_dir": report.keys_dir,
                                           "size_bytes": report.db_bytes,
                                           "keys_bytes": report.keys_bytes,
                                           "check": check}),
                    );
                } else if let Some(keys_dir) = &report.keys_dir {
                    println!(
                        "database backed up to {to} ({size}); private keys copied to {}/ ({}) — \
                         treat that directory as secret",
                        keys_dir.display(),
                        crate::util::format_bytes_binary(report.keys_bytes as i64)
                    );
                } else if *include_keys {
                    println!(
                        "database backed up to {to} ({size}); --include-keys: there is no key \
                         directory at {} to copy",
                        paths.keys_dir.display()
                    );
                } else {
                    println!(
                        "database backed up to {to} ({size}); private keys not included — pass \
                         --include-keys to copy them"
                    );
                }
                // The copy is what was asked for, and it is made and said:
                // its record in the catalog failing is no reason for a caller
                // to throw the copy away (IO-10). So the exit stands.
                if let Err(e) = crate::db::maintenance::record_backup(
                    conn,
                    &report,
                    *include_keys,
                    crate::db::busy::BusyPolicy::DEFAULT,
                ) {
                    let why = if crate::db::busy::is_busy_error(&e) {
                        "catalog busy".to_string()
                    } else {
                        e.to_string()
                    };
                    let copy = match report.check_failure {
                        None => "is complete and checked",
                        Some(_) => "was made, and fails its check",
                    };
                    eprintln!(
                        "warning: the backup at {} {copy}; only its record in the catalog \
                         could not be written ({why}), so the backup-age check will not count it",
                        report.file.display()
                    );
                }
                // Item 365 (Q14): pruned only after a copy that passes its
                // check, so a bad copy never costs a good one; and only after
                // the backup's own report is out, so a removal that fails is
                // said after it, never in its place (r24-delta
                // cartridge-cli-5). The copy stands: the exit is 2.
                if let Some(n) = keep {
                    if report.check_failure.is_some() {
                        if !json_output {
                            println!(
                                "--keep {n}: nothing removed, since the new copy fails its check"
                            );
                        }
                    } else {
                        match crate::db::maintenance::prune_backups(
                            Path::new(to_dir),
                            &report.file,
                            *n as usize,
                            false,
                        ) {
                            // r25-delta cli-db-1: a removal that fails names
                            // the copies removed before it first.
                            Ok(pruned) => {
                                if !json_output
                                    && (pruned.failed.is_none() || !pruned.removed.is_empty())
                                {
                                    print_pruned(*n, &pruned.removed, false);
                                }
                                if let Some(e) = pruned.failed {
                                    eprintln!("error: {e}");
                                    exit_code = crate::error::EXIT_ERROR;
                                }
                            }
                            Err(e) => {
                                eprintln!("error: {e}");
                                exit_code = crate::error::EXIT_ERROR;
                            }
                        }
                    }
                }
            }
        }
        DbCommands::Fsck { repair } => {
            // Issue #247: `dry_run` only changes behaviour when `--repair`
            // is also set: the same report, and the list of what would go
            // instead of its deletion. A plain `fsck` (no `--repair`) never
            // mutates, matching every other `Verdict::ReadOnly` leaf.
            let report = if *repair {
                crate::db::maintenance::db_fsck_repair(conn, dry_run, &mut |action, facts| {
                    crate::cli::consent::confirm(action, facts, assume_yes)
                })?
            } else {
                crate::db::maintenance::db_fsck(conn)?
            };
            // Issue #233: `conn` here may be `db::open_for_repair`'s
            // connection — opened deliberately WITHOUT running `migrate()`,
            // so a repair against it leaves the schema exactly where it
            // started (behind head) until the very next ordinary
            // `db::open()` call. An operator who sees "repaired N rows" and
            // then hits a schema error on the next command must not think
            // the tool is broken, so say so here. Cheap to check
            // unconditionally: on the ordinary (already-migrated) path this
            // is always `false`, so it changes nothing there. The `--json`
            // object below carries `schema_pending` unconditionally,
            // dry run included; the human "note:" line further down,
            // though, is printed only on a real repair (the `else` branch)
            // — the human dry-run branch does not print it, a known gap
            // (issue #257) rather than something this comment should claim
            // is already covered.
            let schema_pending = !crate::db::schema_is_current(conn)?;
            if json_output {
                // No key says these: said beside the document, on stderr.
                if report.dry_run {
                    for line in &report.described {
                        crate::progress::say(&format!("would delete: {line}"));
                    }
                }
                for note in &report.notes {
                    crate::progress::say(&format!("note: {note}"));
                }
                let mut obj = serde_json::json!({
                    "integrity_ok": report.integrity_ok,
                    "issues": report.issues,
                    "repaired": report.repaired,
                    "deleted": report.deleted,
                    "schema_pending": schema_pending,
                });
                if report.dry_run {
                    obj["dry_run"] = serde_json::json!(true);
                }
                crate::render::print_json(&obj);
            } else if report.dry_run {
                println!(
                    "fsck: integrity={}, issues={} (DRY RUN — would repair; no changes made)",
                    crate::render::verdict(if report.integrity_ok { "ok" } else { "FAIL" }),
                    report.issues.len(),
                );
                for issue in &report.issues {
                    println!("  {issue}");
                }
                if !report.described.is_empty() {
                    println!("--repair would delete, after asking:");
                }
                for line in &report.described {
                    println!("  {line}");
                }
                for note in &report.notes {
                    println!("note: {note}");
                }
            } else {
                println!(
                    "fsck: integrity={}, issues={}, repaired={}",
                    crate::render::verdict(if report.integrity_ok { "ok" } else { "FAIL" }),
                    report.issues.len(),
                    report.repaired,
                );
                for issue in &report.issues {
                    println!("  {issue}");
                }
                if !report.described.is_empty() {
                    println!("deleted:");
                }
                for line in &report.described {
                    println!("  {line}");
                }
                // Issue #530: each row deleted, as the event records it.
                for row in &report.deleted {
                    println!("  deleted {row}");
                }
                for note in &report.notes {
                    println!("note: {note}");
                }
                if schema_pending && !*repair {
                    println!(
                        "note: this catalog has not finished migrating: no other command opens \
                         it until the rows whose parent is missing are gone"
                    );
                } else if schema_pending {
                    println!(
                        "note: this repair ran against a database that has not finished \
                         migrating — the next tapectl command will complete the \
                         migration."
                    );
                }
            }
            // issue #45/H10: fsck must not exit 0 when it found real
            // problems. The CODE is computed here; ACTING on it (i.e.
            // terminating the process) stays in `main.rs` — see
            // `fsck_exit_code` there for the exact rule. Unaffected by
            // `dry_run`: a preview that finds issues is exactly as much a
            // warning as a real run that finds and leaves the same issues
            // (i.e. `fsck` with no `--repair` at all) — see
            // `fsck_exit_code_issues_found_but_not_repaired_is_still_warning`.
            exit_code = fsck_exit_code(&report);
        }
        DbCommands::Export => {
            // Full streaming JSON dump of the database (issue #61):
            // schema_version + every user table, enumerated from
            // sqlite_master at runtime. `--json` is a no-op here since
            // the output is unconditionally JSON. Nothing but the JSON
            // document itself may go to stdout on this path.
            let stdout = std::io::stdout();
            let mut writer = std::io::BufWriter::new(stdout.lock());
            crate::db::export::export_json(conn, &mut writer)?;
        }
        DbCommands::Import { path: import_path } => {
            import(paths, import_path, globals)?;
        }
        DbCommands::SettleImport => settle_import(conn, globals)?,
        DbCommands::Stats => {
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let db_size = page_count * page_size;
            let table_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )?;
            // Issue #310: the journals are never pruned (ADR-0012 2026-10-07
            // item 28), so say what the file is made of, and whether that was
            // measured or estimated.
            let sizes = crate::db::stats::table_sizes(conn)?;
            // ...and how fast each journal grew lately (the issue's last
            // piece): rows dated in the trailing window, exact; their
            // bytes, derived.
            let growth = crate::db::stats::journal_growth(conn)?;
            if json_output {
                let tables: Vec<_> = sizes
                    .tables
                    .iter()
                    .map(|t| serde_json::json!({"name": t.name, "rows": t.rows, "bytes": t.bytes}))
                    .collect();
                let journals: Vec<_> = growth
                    .journals
                    .iter()
                    .map(|j| {
                        serde_json::json!({"name": j.name, "date_column": j.date_column,
                                           "rows_in_window": j.rows_in_window,
                                           "bytes_in_window": j.bytes_in_window,
                                           "bytes_per_year": j.bytes_per_year})
                    })
                    .collect();
                crate::render::print_json(
                    &serde_json::json!({"size_bytes": db_size, "tables": table_count,
                                       "pages": page_count,
                                       "size_method": sizes.method.as_str(),
                                       "table_sizes": tables,
                                       "journal_growth": {
                                           "size_method": growth.method.as_str(),
                                           "trailing_days": crate::db::stats::GROWTH_WINDOW_DAYS,
                                           "window_days": growth.window_days,
                                           "journals": journals}}),
                );
            } else {
                println!(
                    "database: {}, {table_count} tables, {page_count} pages",
                    crate::util::format_bytes_binary(db_size)
                );
                println!("table sizes ({}):", sizes.method.describe());
                let width = sizes.tables.iter().map(|t| t.name.len()).max().unwrap_or(0);
                for t in &sizes.tables {
                    println!(
                        "  {:<width$}  {:>10} rows  {:>11}",
                        t.name,
                        t.rows,
                        crate::util::format_bytes_binary(t.bytes)
                    );
                }
                let trailing = crate::db::stats::GROWTH_WINDOW_DAYS;
                println!(
                    "journal growth, trailing {trailing} days ({}):",
                    growth.describe()
                );
                let width = growth
                    .journals
                    .iter()
                    .map(|j| j.name.len())
                    .max()
                    .unwrap_or(0);
                for j in &growth.journals {
                    println!(
                        "  {:<width$}  {:>10} rows  {:>11}  ~{:>11}/year",
                        j.name,
                        j.rows_in_window,
                        crate::util::format_bytes_binary(j.bytes_in_window),
                        crate::util::format_bytes_binary(j.bytes_per_year)
                    );
                }
                if growth.window_days < trailing as f64 {
                    println!(
                        "note: the journals go back only {:.1} days (counted as at least one), \
                         so each /year figure is that span's pace scaled to a year",
                        growth.window_days
                    );
                }
            }
        }
    }
    Ok(exit_code)
}

/// `db import` (issue #530). It takes no catalog connection: `main.rs`
/// dispatches it before the initialization gate and `db::open`, so it runs
/// when the live catalog is missing or will not open, the two states a
/// catalog is put back in.
///
/// The consent the import asks (ADR-0008 Tier 2) is asked here, at the point
/// `db_import` asks it: `--yes` gives it, and a session with no terminal and
/// no `--yes` refuses. Under `--json` the refusal carries the source and the
/// reason.
pub fn import(paths: &TapectlPaths, import_path: &str, globals: Globals) -> Result<()> {
    use crate::db::maintenance::Import;
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let mut consent = |action: &str, facts: &[String]| -> Result<()> {
        crate::cli::consent::confirm(action, facts, assume_yes).map_err(|e| {
            if json_output {
                let reason = e.to_string();
                crate::error::TapectlError::with_json(
                    serde_json::json!({
                        "source": import_path, "consent": "refused", "reason": reason,
                    }),
                    e,
                )
            } else {
                e
            }
        })
    };
    match crate::db::maintenance::db_import(paths, import_path, dry_run, &mut consent)? {
        Import::Previewed {
            destination,
            source_schema_version,
            version_fact,
            kept_fact,
            kept,
            returned_to_service,
            untold,
            later_changes_unread,
            faults,
        } => {
            let faults = crate::db::maintenance::db_import_fault_facts(import_path, &faults);
            let unknown = crate::db::maintenance::db_import_untold_facts(import_path, &untold);
            if json_output {
                // No key says it: said beside the document, on stderr.
                if let Some(unread) = &later_changes_unread {
                    crate::progress::say(&format!("warning: {unread}"));
                }
                for fault in unknown.iter().chain(&faults) {
                    crate::progress::say(&format!("warning: {fault}"));
                }
                crate::render::print_json(&serde_json::json!({
                    "source": import_path, "destination": destination, "dry_run": true,
                    "source_schema_version": source_schema_version,
                    "kept": kept,
                    "returned_to_service":
                        returned_json(returned_to_service.as_deref(), &untold),
                }));
            } else {
                println!(
                    "would import {import_path} over the live database at {destination} — no \
                     changes made"
                );
                println!("  {version_fact}");
                println!("  {}", kept_fact.replacen("is kept", "would be kept", 1));
                for fact in crate::db::maintenance::db_import_returned_facts(
                    import_path,
                    returned_to_service.as_deref(),
                ) {
                    println!("  {}", fact.replacen("returns it", "would return it", 1));
                }
                for fact in &unknown {
                    println!("  {fact}");
                }
                if let Some(unread) = &later_changes_unread {
                    println!("  {unread}");
                }
                for fault in &faults {
                    println!("  {fault}");
                }
            }
        }
        Import::Imported {
            source_schema_version,
            kept,
            returned_to_service,
            untold,
            faults,
            keys,
        } => {
            let mut faults = crate::db::maintenance::db_import_fault_lines(&faults);
            faults.extend(crate::db::maintenance::db_import_key_lines(paths, &keys));
            if json_output {
                // No key says it: said beside the document, on stderr.
                for fact in crate::db::maintenance::db_import_untold_facts(import_path, &untold) {
                    crate::progress::say(&format!("warning: {fact}"));
                }
                for line in &faults {
                    crate::progress::say(line);
                }
                crate::render::print_json(&serde_json::json!({
                    "source": import_path, "status": "imported",
                    "source_schema_version": source_schema_version,
                    "kept": kept,
                    "returned_to_service":
                        returned_json(returned_to_service.as_deref(), &untold),
                }));
            } else {
                for line in crate::db::maintenance::db_import_closing_lines(
                    import_path,
                    kept.as_deref(),
                    returned_to_service.as_deref(),
                    &untold,
                ) {
                    println!("{line}");
                }
                for line in &faults {
                    println!("{line}");
                }
            }
        }
    }
    Ok(())
}

/// `db settle-import` (the owner's ruling of 2026-12-23): the operator's word
/// that what an import brought back has been looked at. Tier 2 (ADR-0008).
/// The marks are read again inside the transaction, and what was answered on
/// is what is settled.
fn settle_import(conn: &Connection, globals: Globals) -> Result<()> {
    use crate::db::marks::{self, UnsettledImports};
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    let Some(open) = UnsettledImports::of(&marks::open(conn, None)?) else {
        if json_output {
            crate::render::print_json(
                &serde_json::json!({"settled": 0, "imports": [], "volumes": []}),
            );
        } else {
            println!("no import waits to be settled");
        }
        return Ok(());
    };
    let json = |settled: usize| {
        let mut doc = serde_json::json!({
            "settled": settled,
            "imports": open.each.iter().map(|(at, file, compared, detail)| serde_json::json!({
                "imported_at": crate::render::json_time(at), "source": file,
                "compared": compared, "replaced": detail,
            })).collect::<Vec<_>>(),
            "volumes": open.in_doubt.iter().map(|(label, was)| serde_json::json!({
                "label": label, "was": was,
            })).collect::<Vec<_>>(),
        });
        if dry_run {
            doc["dry_run"] = serde_json::json!(true);
        }
        doc
    };
    let mut facts = vec![format!(
        "settle it last. First {}: a version made before that can take a number such a tape \
         already holds",
        marks::REBUILD_FIRST
    )];
    facts.extend(open.each.iter().map(|(at, file, compared, detail)| {
        format!(
            "imported {} from {file}; {detail}{}",
            crate::render::table_time(at),
            if *compared {
                ""
            } else {
                "; what it brought back into service may be no copy any more"
            }
        )
    }));
    facts.extend(open.in_doubt.iter().map(|(label, was)| {
        format!(
            "volume \"{label}\" was {was} in the catalog replaced, and counts as a copy here: \
             from now on like any other"
        )
    }));
    if open.in_doubt.is_empty() && !open.not_compared() {
        facts.push("no volume it brought back into service counts as a copy now".into());
    }
    if dry_run {
        if json_output {
            crate::render::print_json(&json(0));
        } else {
            println!("would settle, with no changes made:");
            for fact in &facts {
                println!("  {fact}");
            }
        }
        return Ok(());
    }
    crate::cli::consent::confirm("settle the import", &facts, assume_yes).map_err(|e| {
        if json_output {
            let reason = e.to_string();
            let mut doc = json(0);
            doc["consent"] = serde_json::json!("refused");
            doc["reason"] = serde_json::json!(reason);
            crate::error::TapectlError::with_json(doc, e)
        } else {
            e
        }
    })?;
    let tx = crate::db::busy::immediate_tx(conn)?;
    if UnsettledImports::of(&marks::open(&tx, None)?).as_ref() != Some(&open) {
        return Err(crate::error::TapectlError::Other(
            "db settle-import refused: what is not settled changed while the question waited. \
             Nothing was changed; run it again"
                .into(),
        ));
    }
    let settled = marks::settle_imports(&tx)?;
    tx.commit()?;
    if json_output {
        crate::render::print_json(&json(settled));
    } else {
        println!(
            "settled {}",
            crate::render::plural(settled as i64, "import", "imports")
        );
    }
    Ok(())
}

/// `db import --json`'s `returned_to_service` (review 16 CP-2): the volumes
/// the backup holds sealed that the replaced catalog had retired, erased or
/// quarantined, each with what that catalog said of it (the one an earlier
/// import replaced, for a volume only that import brought back); `null` when nothing
/// was compared (no catalog was here, or the one here did not read), or when
/// what was compared found none and could not judge every volume. That is not
/// an empty list, which is a comparison that found none.
fn returned_json(
    returned: Option<&[crate::db::maintenance::ReturnedToService]>,
    untold: &crate::db::maintenance::Untold,
) -> serde_json::Value {
    match returned {
        None => serde_json::Value::Null,
        Some([]) if !untold.knows_the_volumes() => serde_json::Value::Null,
        Some(list) => list
            .iter()
            .map(|v| serde_json::json!({"label": v.label, "status": v.status, "condition": v.condition}))
            .collect(),
    }
}

/// Decide the process exit code for `db fsck` from its report (issue
/// #45/H10). Mirrors the `audit` convention: 0=clean, 1=warning,
/// 2=violation.
///
/// - The integrity check itself failing is a violation, full stop — no
///   amount of orphan-row repair changes that.
/// - Any other issue (e.g. orphaned rows) is a warning regardless of
///   whether `--repair` fixed it: an unrepaired finding (fsck run without
///   `--repair`) is still a finding nobody should see reported as a clean
///   0 — that is exactly the "reports success while finding problems" bug
///   this ticket exists to kill. It just isn't tape/DB corruption, so it's
///   1, not 2.
/// - No issues at all is genuinely clean.
pub fn fsck_exit_code(report: &crate::db::maintenance::FsckReport) -> i32 {
    if !report.integrity_ok {
        crate::error::EXIT_ERROR
    } else if !report.issues.is_empty() {
        crate::error::EXIT_WARNING
    } else {
        crate::error::EXIT_SUCCESS
    }
}

/// `db backup --keep N`'s line: what it removed, or would, by name.
fn print_pruned(keep: u32, removed: &[std::path::PathBuf], dry_run: bool) {
    let names: Vec<String> = removed
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    match (names.is_empty(), dry_run) {
        (true, _) => println!("--keep {keep}: no older backups to remove"),
        (false, false) => println!(
            "--keep {keep}: removed {} ({})",
            crate::render::plural(names.len() as i64, "older backup", "older backups"),
            names.join(", ")
        ),
        (false, true) => println!(
            "--keep {keep}: would remove {} ({})",
            crate::render::plural(names.len() as i64, "older backup", "older backups"),
            names.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::maintenance::FsckReport;

    #[test]
    fn fsck_exit_code_clean_is_success() {
        let report = FsckReport {
            integrity_ok: true,
            issues: vec![],
            repaired: 0,
            deleted: vec![],
            described: vec![],
            dry_run: false,
            notes: vec![],
        };
        assert_eq!(fsck_exit_code(&report), crate::error::EXIT_SUCCESS);
    }

    #[test]
    fn fsck_exit_code_broken_integrity_is_violation() {
        let report = FsckReport {
            integrity_ok: false,
            issues: vec!["integrity_check: corrupted".to_string()],
            repaired: 0,
            deleted: vec![],
            described: vec![],
            dry_run: false,
            notes: vec![],
        };
        assert_eq!(fsck_exit_code(&report), crate::error::EXIT_ERROR);
    }

    #[test]
    fn fsck_exit_code_broken_integrity_is_violation_even_if_other_things_repaired() {
        // Integrity failure outranks repair count — repairing orphan rows
        // does not paper over a corrupted database.
        let report = FsckReport {
            integrity_ok: false,
            issues: vec!["integrity_check: corrupted".to_string(), "1 orphan".into()],
            repaired: 1,
            deleted: vec![],
            described: vec![],
            dry_run: false,
            notes: vec![],
        };
        assert_eq!(fsck_exit_code(&report), crate::error::EXIT_ERROR);
    }

    #[test]
    fn fsck_exit_code_issues_found_and_repaired_is_warning() {
        let report = FsckReport {
            integrity_ok: true,
            issues: vec!["3 orphaned write records".to_string()],
            repaired: 1,
            deleted: vec![],
            described: vec![],
            dry_run: false,
            notes: vec![],
        };
        assert_eq!(fsck_exit_code(&report), crate::error::EXIT_WARNING);
    }

    #[test]
    fn fsck_exit_code_issues_found_but_not_repaired_is_still_warning() {
        // Ran without --repair: nothing got fixed (repaired == 0), but the
        // finding is real and must not be swallowed as a clean 0.
        let report = FsckReport {
            integrity_ok: true,
            issues: vec!["3 orphaned write records".to_string()],
            repaired: 0,
            deleted: vec![],
            described: vec![],
            dry_run: false,
            notes: vec![],
        };
        assert_eq!(fsck_exit_code(&report), crate::error::EXIT_WARNING);
    }
}
