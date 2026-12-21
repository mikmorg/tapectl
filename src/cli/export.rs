//! `unit export`: a unit's latest staged slices copied to a directory, with
//! MANIFEST.toml, SHA256SUMS and RECOVERY.md beside them (moved from
//! `cli/operations.rs`, A6).

use crate::error::IoAt;
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tracing::info;

use crate::cli::Globals;
use crate::db::queries;
use crate::error::{Result, TapectlError};

/// The tracing target this command's event carried in `cli/operations.rs`,
/// kept so a log filter or a reader of the log finds it where it always did:
/// the move is not a change in what the log says (ADR-0012 item 347).
const LOG_TARGET: &str = "tapectl::cli::operations";

/// Export encrypted slices to a directory.
pub fn export_unit(
    conn: &Connection,
    unit_name: &str,
    dest_dir: &str,
    globals: Globals,
) -> Result<()> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Select a SINGLE stage_set — the latest staged one for this unit — so the
    // export never interleaves slices from two stagings (H11). Two stage sets
    // staged simultaneously (a re-stage, or two versions) would otherwise land
    // duplicate slice numbers in one directory and an heir following
    // RECOVERY.md would get an ambiguous, unrestorable set.
    let (stage_set_id, snapshot_version, compression, num_slices): (
        i64,
        i64,
        Option<String>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT ss.id, s.version, ss.compression, ss.num_slices
             FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.unit_id = ?1 AND ss.status = 'staged'
             ORDER BY ss.created_at DESC, ss.id DESC
             LIMIT 1",
            params![unit.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|e| {
            crate::cli::not_found_or_db_error(e, || {
                TapectlError::Other(format!(
                    "no staged slices for unit \"{unit_name}\" — run `tapectl stage create` first"
                ))
            })
        })?;

    let mut stmt = conn.prepare(
        "SELECT sl.staging_path, sl.slice_number, sl.encrypted_bytes, sl.sha256_encrypted
         FROM stage_slices sl
         WHERE sl.stage_set_id = ?1
         ORDER BY sl.slice_number",
    )?;
    let rows: Vec<(Option<String>, i64, i64, String)> = stmt
        .query_map(params![stage_set_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // ADR-0012 item 352 (Q58): every slice of the chosen set must be in
    // staging. A slice released one by one, or never restaged, would give
    // an export that reports success and cannot be restored: refuse, and
    // name the numbers.
    let expected = num_slices
        .unwrap_or(0)
        .max(rows.iter().map(|r| r.1).max().unwrap_or(0));
    let present: std::collections::HashSet<i64> = rows
        .iter()
        .filter(|(path, ..)| path.is_some())
        .map(|r| r.1)
        .collect();
    let missing: Vec<i64> = (1..=expected).filter(|n| !present.contains(n)).collect();
    if !missing.is_empty() && !present.is_empty() {
        let them = if missing.len() == 1 { "it" } else { "them" };
        let which = if missing.len() == 1 {
            format!("slice {} is", missing[0])
        } else {
            let list: Vec<String> = missing.iter().map(i64::to_string).collect();
            format!("slices {} are", list.join(", "))
        };
        let text = format!(
            "cannot export unit \"{unit_name}\": {which} not in staging (released, or not \
             staged again), so the export would be missing {them}; read {them} back with \
             `tapectl volume read-slices {unit_name} --from <LABEL>`"
        );
        let err = TapectlError::Other(text);
        return Err(if json_output {
            TapectlError::with_json(
                serde_json::json!({
                    "unit": unit_name,
                    "stage_set_id": stage_set_id,
                    "missing_slices": missing,
                    "refused": true,
                    "reason": err.to_string(),
                }),
                err,
            )
        } else {
            err
        });
    }

    let slices: Vec<(String, i64, i64, String)> = rows
        .into_iter()
        .filter_map(|(path, n, size, sha)| path.map(|p| (p, n, size, sha)))
        .collect();

    if slices.is_empty() {
        return Err(TapectlError::Other(format!(
            "no staged slices for unit \"{unit_name}\" — run `tapectl stage create` first"
        )));
    }

    // Issue #247: checked after both refusals above (so a dry run still
    // refuses a unit with nothing staged, the same shape `location add`'s
    // duplicate-name check keeps ahead of its own dry branch) but before
    // `fs::create_dir_all` — the first side effect. No half-written export:
    // not even an empty destination directory.
    if dry_run {
        let total: i64 = slices.iter().map(|(_, _, size, _)| size).sum();
        if json_output {
            crate::render::print_json(&serde_json::json!({
                "unit": unit_name, "slices": slices.len(), "total_bytes": total,
                "destination": dest_dir, "dry_run": true,
            }));
        } else {
            println!(
                "would export {} ({}) from \"{unit_name}\" to {dest_dir} (DRY RUN — \
                 no changes made)",
                crate::render::plural(slices.len() as i64, "slice", "slices"),
                crate::util::format_bytes_binary(total),
            );
        }
        return Ok(());
    }

    fs::create_dir_all(dest_dir).at("make the export folder", Path::new(dest_dir))?;
    let mut total = 0i64;
    let mut manifest_entries = Vec::new();

    let archive_base =
        crate::staging::archive_base_name(&unit.uuid, snapshot_version, stage_set_id);
    for (src, num, size, sha256) in &slices {
        let src_path = Path::new(src);
        let file_name = crate::staging::slice_file_name(&archive_base, *num as u64);
        let dest_file = Path::new(dest_dir).join(&file_name);
        fs::copy(src_path, &dest_file).at("copy a slice to", &dest_file)?;
        total += size;
        manifest_entries.push((*num, file_name, *size, sha256.clone()));
        info!(target: LOG_TARGET, slice = num, dest = %dest_file.display(), "exported");
    }

    // Write MANIFEST.toml
    let mut manifest = format!(
        "# tapectl unit export manifest\n\
         # Generated by tapectl — do not edit\n\n\
         [export]\n\
         unit = \"{unit_name}\"\n\
         snapshot_version = {snapshot_version}\n\
         stage_set_id = {stage_set_id}\n\
         total_slices = {}\n\
         total_bytes = {total}\n\
         exported_at = \"{}\"\n\n\
         [[slices]]\n",
        slices.len(),
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
    );
    // Overwrite the last [[slices]] header — build all entries
    manifest.truncate(manifest.len() - "[[slices]]\n".len());
    for (num, filename, size, sha256) in &manifest_entries {
        manifest.push_str(&format!(
            "[[slices]]\n\
             number = {num}\n\
             file = \"{filename}\"\n\
             encrypted_bytes = {size}\n\
             sha256_encrypted = \"{sha256}\"\n\n",
        ));
    }
    let at = Path::new(dest_dir).join("MANIFEST.toml");
    fs::write(&at, &manifest).at("write", &at)?;

    // SHA256SUMS in the exact format `sha256sum -c` expects — "<hash>  <file>",
    // two spaces. The old awk-in-RECOVERY.md recipe emitted three spaces, which
    // sha256sum rejects, so the documented verification step always failed.
    let mut sums = String::new();
    for (_num, filename, _size, sha256) in &manifest_entries {
        sums.push_str(&format!("{sha256}  {filename}\n"));
    }
    let at = Path::new(dest_dir).join("SHA256SUMS");
    fs::write(&at, &sums).at("write", &at)?;

    let last_slice = manifest_entries.len();

    // Each slice is compressed alone, after the cut and before it is
    // encrypted (ADR-0012 item 284), so it is decrypted, then decompressed
    // by itself; the slices joined in order are the tar stream.
    let (decompressor_need, decrypt_pipe) = match compression.as_deref() {
        Some(alg @ ("gzip" | "xz" | "zstd")) => {
            let tool = match alg {
                "gzip" => "gzip",
                "xz" => "xz",
                _ => "zstd",
            };
            (
                format!("- `{tool}` (each slice was compressed alone with {alg})\n"),
                format!(" | {tool} -dc"),
            )
        }
        _ => (String::new(), String::new()),
    };

    // Write RECOVERY.md
    let recovery = format!(
        "# Recovery Instructions\n\n\
         ## Unit: {unit_name}\n\
         ## Snapshot version: {snapshot_version}\n\n\
         ### Prerequisites\n\n\
         - `age` CLI, version 1.3.0 or later (age-encryption.org). Every slice since \
         tapectl 2.2.0 is sealed to post-quantum keys (age's mlkem768x25519 \
         recipients), which only age 1.3.0 or later reads: the age that Debian 13 and \
         Ubuntu 26.04 install (1.2.1), every older age, and `rage` 0.11 cannot. Take a \
         release of 1.3.0 or later from github.com/FiloSottile/age/releases, whose Linux \
         build needs no installation; `age --version` says which you have\n\
         - `tar` (GNU tar)\n\
         {decompressor_need}\
         - The age secret key used to encrypt this data\n\n\
         ### Steps\n\n\
         1. Verify the encrypted slices against their checksums:\n\
         ```bash\n\
         sha256sum -c SHA256SUMS\n\
         ```\n\n\
         2. Decrypt each slice (the slices share the base name `{archive_base}`):\n\
         ```bash\n\
         for f in *.tar.age; do\n\
           age -d -i YOUR_KEY.age.key \"$f\"{decrypt_pipe} > \"${{f%.age}}\"\n\
         done\n\
         ```\n\n\
         3. Join the slices in order and extract the tar stream:\n\
         ```bash\n\
         for n in $(seq 1 {last_slice}); do cat \"{archive_base}.$n.tar\"; done \\\n\
           | tar -x -f - -C /destination/path\n\
         ```\n",
    );
    let at = Path::new(dest_dir).join("RECOVERY.md");
    fs::write(&at, &recovery).at("write", &at)?;

    if json_output {
        crate::render::print_json(
            &serde_json::json!({"unit": unit_name, "slices": slices.len(), "total_bytes": total, "destination": dest_dir}),
        );
    } else {
        println!(
            "exported {} ({}) to {}",
            crate::render::plural(slices.len() as i64, "slice", "slices"),
            crate::util::format_bytes_binary(total),
            dest_dir,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit with one 'staged' set of `n` slices; each `(number, Some(name))`
    /// has a staging file of that name in `dir`, each `(number, None)` has
    /// been released (no staging path). The set's base name is `u1_v1_s1`.
    fn seed_set(conn: &Connection, dir: &Path, slices: &[(i64, Option<&str>)]) {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
            [conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp')",
            [conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
             VALUES (?1, 'staged', 1024, ?2)",
            params![conn.last_insert_rowid(), slices.len() as i64],
        )
        .unwrap();
        let set_id = conn.last_insert_rowid();
        for (n, name) in slices {
            let path = name.map(|name| {
                let p = dir.join(name);
                std::fs::write(&p, format!("slice {n}")).unwrap();
                p.to_string_lossy().to_string()
            });
            conn.execute(
                "INSERT INTO stage_slices
                    (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain,
                     sha256_encrypted, staging_path)
                 VALUES (?1, ?2, 5, 5, 'p', 'e', ?3)",
                params![set_id, n, path],
            )
            .unwrap();
        }
    }

    /// ADR-0012 item 352 (Q58, finding U2): a `read-slices` restore stages a
    /// slice as `slice_<id>.dat`; the export still names each file by its
    /// number in the set's base name, and RECOVERY.md's loop names them.
    /// Positive control: the same export of ordinarily named files gives the
    /// same names.
    #[test]
    fn export_names_each_slice_by_number_whatever_the_staging_file_is_called() {
        for names in [
            ["slice_57.dat", "slice_58.dat"],
            ["u1_v1_s1.1.tar.age", "u1_v1_s1.2.tar.age"],
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            seed_set(
                &conn,
                tmp.path(),
                &[(1, Some(names[0])), (2, Some(names[1]))],
            );
            let dest = tmp.path().join("out");
            export_unit(&conn, "unit1", dest.to_str().unwrap(), Globals::default()).unwrap();
            for n in 1..=2 {
                let f = dest.join(format!("u1_v1_s1.{n}.tar.age"));
                assert_eq!(
                    std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{f:?}: {e}")),
                    format!("slice {n}")
                );
            }
            let manifest = std::fs::read_to_string(dest.join("MANIFEST.toml")).unwrap();
            assert!(
                manifest.contains("file = \"u1_v1_s1.2.tar.age\""),
                "{manifest}"
            );
            let sums = std::fs::read_to_string(dest.join("SHA256SUMS")).unwrap();
            assert!(sums.contains("  u1_v1_s1.1.tar.age\n"), "{sums}");
            let recovery = std::fs::read_to_string(dest.join("RECOVERY.md")).unwrap();
            assert!(recovery.contains("cat \"u1_v1_s1.$n.tar\""), "{recovery}");
            assert!(recovery.contains("seq 1 2"), "{recovery}");
            assert!(!dest.join(names[0]).exists() || names[0].starts_with("u1_v1"));
        }
    }

    /// Review 15 #20 (B8-5): RECOVERY.md, the export's only guide, says
    /// that age 1.3.0 or later is needed and why, in File 1's words, and
    /// where to get one.
    #[test]
    fn export_recovery_says_age_1_3_is_needed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = crate::db::open_memory().unwrap();
        seed_set(&conn, tmp.path(), &[(1, Some("u1_v1_s1.1.tar.age"))]);
        let dest = tmp.path().join("out");
        export_unit(&conn, "unit1", dest.to_str().unwrap(), Globals::default()).unwrap();
        let recovery = std::fs::read_to_string(dest.join("RECOVERY.md")).unwrap();
        for required in [
            "`age` CLI, version 1.3.0 or later (age-encryption.org)",
            "which only age 1.3.0 or later reads: the age that Debian 13 and Ubuntu 26.04 \
             install (1.2.1), every older age, and `rage` 0.11 cannot",
            "github.com/FiloSottile/age/releases",
            "`age --version` says which you have",
        ] {
            assert!(
                recovery.contains(required),
                "missing {required:?}:\n{recovery}"
            );
        }
    }

    /// ADR-0012 item 352 (Q58, finding U2): a set with a slice not in staging
    /// (released one by one) is refused, in text and in `--json`, naming the
    /// missing numbers, and nothing is written, a dry run included.
    #[test]
    fn export_refuses_a_set_with_a_slice_missing_from_staging() {
        for dry_run in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let conn = crate::db::open_memory().unwrap();
            seed_set(
                &conn,
                tmp.path(),
                &[(1, None), (2, Some("u1_v1_s1.2.tar.age")), (3, None)],
            );
            let dest = tmp.path().join("out");
            let globals = Globals {
                json: true,
                dry_run,
                ..Globals::default()
            };
            let err = export_unit(&conn, "unit1", dest.to_str().unwrap(), globals).unwrap_err();
            let text = err.to_string();
            assert!(text.contains("slices 1, 3"), "{text}");
            assert!(text.contains("not in staging"), "{text}");
            // U2 (round 3): plural "them", and the remedy named.
            assert!(text.contains("missing them;"), "{text}");
            assert!(
                text.contains("tapectl volume read-slices unit1 --from <LABEL>"),
                "{text}"
            );
            let payload = match &err {
                TapectlError::WithJson { payload, .. } => payload.as_ref().clone(),
                other => panic!("no JSON payload on {other:?}"),
            };
            assert_eq!(payload["missing_slices"], serde_json::json!([1, 3]));
            assert_eq!(payload["unit"], "unit1");
            assert_eq!(payload["refused"], true);
            assert!(payload["reason"].as_str().unwrap().contains("slices 1, 3"));
            assert!(!dest.exists(), "a refused export wrote nothing");
            // Text mode: the same refusal, no payload needed.
            let globals = Globals {
                dry_run,
                ..Globals::default()
            };
            let err = export_unit(&conn, "unit1", dest.to_str().unwrap(), globals).unwrap_err();
            assert!(err.to_string().contains("slices 1, 3"));
        }
    }

    /// Positive control for the refusal: a set whose slices are all in staging
    /// is not refused (the first test), and a single missing slice is named
    /// in the singular.
    #[test]
    fn export_refusal_names_one_missing_slice_in_the_singular() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = crate::db::open_memory().unwrap();
        seed_set(&conn, tmp.path(), &[(1, Some("a.dat")), (2, None)]);
        let dest = tmp.path().join("out");
        let err = export_unit(&conn, "unit1", dest.to_str().unwrap(), Globals::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("slice 2 "), "{err}");
        // Positive control for the pronoun: one slice is "it".
        assert!(err.contains("missing it;"), "{err}");
        assert!(
            err.contains("tapectl volume read-slices unit1 --from <LABEL>"),
            "{err}"
        );
    }

    /// ADR-0012 item 347 (backlog A6: "export.rs's LOG_TARGET has no pin
    /// (db/maintenance.rs has one)"): the event `unit export` brought here
    /// from `cli/operations.rs` prints the target it always printed. `main`'s
    /// stderr layer and the session-log tee both print an event's target, so
    /// a target that followed the move would change the line. The event is
    /// driven for real, under a subscriber built as `main`'s is, as
    /// `db::maintenance`'s pin drives `db backup`'s; the positive control is
    /// an event with no target, which shows this module's own.
    #[test]
    fn the_moved_export_event_keeps_its_operations_rs_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'unit1', ?1, 'mtime_size', 1, 'active')",
            [conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp')",
            [conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 1024)",
            [conn.last_insert_rowid()],
        )
        .unwrap();
        let slice = tmp.path().join("unit1.1.tar.age");
        std::fs::write(&slice, b"slice").unwrap();
        conn.execute(
            "INSERT INTO stage_slices
                (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain,
                 sha256_encrypted, staging_path)
             VALUES (?1, 1, 5, 5, 'p', 'e', ?2)",
            params![conn.last_insert_rowid(), slice.to_string_lossy()],
        )
        .unwrap();
        let dest = tmp.path().join("out");

        let ((), text) = crate::progress::heard::events_during(
            tracing_subscriber::filter::LevelFilter::DEBUG,
            || {
                export_unit(&conn, "unit1", dest.to_str().unwrap(), Globals::default()).unwrap();
                tracing::info!("A6-control");
            },
        );
        let line_of = |needle: &str| -> String {
            text.lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no event says {needle:?}:\n{text}"))
                .to_string()
        };
        let exported = line_of("exported");
        assert!(
            exported.contains(" tapectl::cli::operations: "),
            "printed under another target: {exported}"
        );
        let control = line_of("A6-control");
        assert!(
            control.contains(" tapectl::cli::export::tests: "),
            "positive control: an event with no target prints its module: {control}"
        );
    }
}
