//! `quick-archive`: unit init, snapshot, stage and `volume write` in one
//! command (moved from `cli/operations.rs`, A6).

use rusqlite::{Connection, OptionalExtension};

use crate::cli::Globals;
use crate::config::{Config, TapectlPaths};
use crate::error::{Result, TapectlError};

/// The labels this archive already has, newest first, for the missing-volume
/// error to name.
///
/// The error used to end "`tapectl volume list` shows the labels you already
/// have". There is no `volume list` subcommand (issue #190) — and there is no
/// other command that lists volume labels either: `report capacity` and
/// the catalog summary give counts, `catalog locate` answers a different question,
/// and `report copies` lists only volumes that already carry a unit, so it
/// cannot show the initialized-but-unwritten volume this error is about. So the
/// error answers the question itself instead of naming a command.
fn known_volume_labels(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare(
        "SELECT label FROM volumes ORDER BY COALESCE(first_write, created_at) DESC, id DESC",
    ) {
        Ok(s) => s,
        // Listing existing labels is a courtesy on an error path; failing to
        // gather them must never replace the real error with a database one.
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

/// What `quick-archive` says when its `--volume` label does not exist.
///
/// Pure, and separate from the check, for the same reason
/// `config::no_lto_backend_error` is (#124b): the bare
/// `error: volume not found: VOL-Q` said nothing about the contract or the
/// fix, and cost a real debugging detour — the lifecycle suite's quick-archive
/// scenario had no `volume init` at all, and #128 recorded the resulting
/// failure as a single-cartridge media limitation rather than a missing setup
/// step.
fn missing_volume_error(volume: &str, device: &str, known: &[String]) -> TapectlError {
    // At most ten, so an archive with hundreds of tapes does not bury the
    // instruction above it; the count tells the operator there are more.
    const SHOWN: usize = 10;
    let have = if known.is_empty() {
        "This archive has no volumes yet — the command above creates its first.".to_string()
    } else {
        let listed = known
            .iter()
            .take(SHOWN)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if known.len() > SHOWN {
            format!(
                "Volumes you already have ({} total, most recent first): {listed}, …",
                known.len()
            )
        } else {
            format!("Volumes you already have: {listed}")
        }
    };
    TapectlError::Other(format!(
        "volume \"{volume}\" does not exist\n\n\
         quick-archive writes to a volume that is already initialized — it does \
         not create one.\n\
         Initialize it first, then re-run this command:\n\n    \
         tapectl volume init {volume} --device {device}\n\n\
         {have}"
    ))
}

/// The volume with this label, as `(id, status, observed_condition)`, or
/// `None` when there is none. Separated from `quick_archive` so the
/// pre-flight can be tested without a tape device or a staging pipeline.
fn volume_row(conn: &Connection, label: &str) -> Result<Option<(i64, String, String)>> {
    Ok(conn
        .query_row(
            "SELECT id, status, observed_condition FROM volumes WHERE label = ?1",
            rusqlite::params![label],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

/// quick-archive's own write flags, `--prewrite-hash` and `--full-confirm`,
/// named by field rather than passed as loose `bool`s beside the globals
/// (review finding A14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuickArchiveOptions {
    /// `--prewrite-hash`; see `volume write --prewrite-hash`.
    pub prewrite_hash: bool,
    /// `--full-confirm`; see `volume write --full-confirm`.
    pub full_confirm: bool,
}

/// `tapectl quick-archive`: unit init -> snapshot -> stage -> write.
#[allow(clippy::too_many_arguments)]
pub fn quick_archive(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    path: &str,
    tenant: &str,
    volume: &str,
    tag: &[String],
    device: Option<&str>,
    options: QuickArchiveOptions,
    globals: Globals,
) -> Result<()> {
    let QuickArchiveOptions {
        prewrite_hash,
        full_confirm,
    } = options;
    let Globals {
        json: json_output,
        dry_run,
        yes: assume_yes,
    } = globals;
    // Issue #247: quick-archive is unit init -> snapshot -> stage -> `volume
    // write`. A real preview would have to stage the unit for real and
    // re-derive the write-session layout to know what would land on tape —
    // most of the work with none of the safety, the identical reasoning
    // `volume write`'s own refusal gives (`cli::volume::run`). Checked as
    // the FIRST statement, above `write_device`, so the refusal can never
    // itself resolve a backend or open the drive — the exact ordering
    // `catalog rebuild`'s refusal uses ahead of `resolve_device`.
    if dry_run {
        return Err(crate::cli::refuse_dry_run(
            "quick-archive",
            "it ends in `volume write`, and a real preview would have to stage the unit for \
             real and re-derive the write-session layout to know what would be written. \
             Stage it yourself (`unit init`, `snapshot create`, `stage create`) and run \
             `volume plan` for an estimate with no drive required.",
        ));
    }
    // quick-archive ends in `volume write`, so `--device` resolves STRICTLY
    // (ADR-0010, "Backends resolve by device"): the drive must be a
    // configured backend, because the write path needs its usable-capacity
    // factor, ENOSPC buffer and sg node.
    let device = &crate::cli::write_device(config, device)?;

    // Step 0: the volume must already exist.
    //
    // Without this, the label is not looked up until deep inside
    // `volume_write` — by which time steps 1-3 have created a unit, taken a
    // snapshot and staged an encrypted slice set. The operator saw three
    // success lines followed by a bare "volume not found", with staged data
    // left behind to clean up (#132). Checking first costs one query and makes
    // the failure free.
    //
    // quick-archive deliberately does NOT initialize the volume itself. That
    // keeps `volume init`'s device/blank-cartridge checks and ADR-0003's
    // refusal to touch a sealed tape in one place. Whether "quick" ought to
    // imply auto-init is a separate question, left open on #132.
    let Some((volume_id, status, observed_condition)) = volume_row(conn, volume)? else {
        return Err(missing_volume_error(
            volume,
            device,
            &known_volume_labels(conn),
        ));
    };
    // ...and it must be one `volume write` will accept (ADR-0012 item 354,
    // Q66): the same guard `collection plan` applies before it stages
    // (#224), and the pre-contact pair `volume write` adds (an unresolved write
    // session, a recorded seal; item 355 Q72), so a sealed, retired,
    // quarantined or mid-write label is refused before the unit, snapshot and
    // stage set are made, not after.
    crate::volume::write::write_catalog_guard(
        conn,
        volume,
        volume_id,
        &status,
        &observed_condition,
    )?;

    // Step 1: init unit — under the operator's config, so `[defaults]
    // checksum_mode` applies as it does for `unit init` (issue #347).
    // `init_unit` resolves against built-in defaults instead.
    let unit_id = crate::unit::init_unit_with_config(conn, config, path, tenant, None, tag, None)?;
    let unit_name: String = conn.query_row(
        "SELECT name FROM units WHERE id = ?1",
        rusqlite::params![unit_id],
        |row| row.get(0),
    )?;
    // Under `--json` the step lines go to stderr, so stdout keeps to the one
    // document (ADR-0012 item 212; finding U1), as `collection run --init`'s
    // interim line does.
    let step = |line: String| {
        if json_output {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    };
    step(format!("unit \"{unit_name}\" initialized"));
    // Step 2: snapshot
    let snap_id = crate::staging::snapshot_create(conn, &unit_name, config)?;
    step(format!("snapshot created (id={snap_id})"));
    // Step 3: stage
    let ss_id = crate::staging::stage_create(conn, paths, config, snap_id, assume_yes)?;
    step(format!("staged (stage_set={ss_id})"));
    // Step 4: write
    // force=false: quick-archive writes to a caller-provided volume
    // label with no override surface of its own (issue #27 scopes
    // --force to `volume init`/`volume write` only).
    crate::volume::write::volume_write(
        conn,
        paths,
        config,
        crate::volume::write::WriteRequest::new(
            volume,
            crate::volume::write::WriteFlags {
                force: false,
                allow_missing_escrow: false,
                prewrite_hash,
                full_confirm,
                assume_yes,
            },
        ),
        crate::volume::write::WriteDrive::device(device, 512 * 1024),
    )?;
    // ADR-0012 item 352 (Q59): what follows a seal follows it here as it
    // does after `volume write`: the staging release, judged by the copy
    // floor, and the one next-copy command.
    let done = follow_the_seal(conn, config, volume);
    if json_output {
        crate::render::print_json(&done_json(&unit_name, volume, &done));
    } else {
        println!("quick-archive complete: \"{unit_name}\" written to \"{volume}\"");
        crate::cli::volume::print_staging_release(volume, &done.release);
        if let Some(next) = &done.next {
            println!("{}", crate::cli::volume::next_copy_line(next));
        }
    }
    Ok(())
}

/// What followed `quick-archive`'s seal: the staging release and what the
/// units written still need (the write family's own types).
#[derive(Debug)]
struct Followed {
    release: crate::staging::post_seal::StagingRelease,
    next: Option<crate::policy::coverage::NextCopy>,
}

/// [`crate::staging::post_seal::follow`] as `volume write` runs it with its
/// defaults (no move, nothing kept), then the next copy
/// ([`crate::cli::volume::next_copy_after`]). Run only once the write
/// returned `Ok`: sealed and confirmed. Never fails: the copy stands.
fn follow_the_seal(conn: &Connection, config: &Config, volume: &str) -> Followed {
    use crate::staging::post_seal::{self, AfterSeal};
    let post_seal::Followed { release, .. } =
        post_seal::follow(conn, config, volume, AfterSeal::keeping(false));
    let next = crate::cli::volume::next_copy_after(conn, config, volume);
    Followed { release, next }
}

/// `quick-archive --json`: the keys it always had, plus the release's keys
/// as `volume write --json` has them
/// ([`crate::cli::volume::staging_release_json`]) and its `next_command`.
fn done_json(unit_name: &str, volume: &str, done: &Followed) -> serde_json::Value {
    let mut doc = crate::cli::volume::staging_release_json(
        serde_json::json!({"unit": unit_name, "volume": volume, "status": "completed"}),
        &done.release,
    );
    if let Some(obj) = doc.as_object_mut() {
        obj.insert(
            "next_command".into(),
            done.next
                .as_ref()
                .and_then(crate::cli::volume::next_copy_command)
                .into(),
        );
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries;

    /// quick-archive's world: tenants `op` and `alice`, an escrow
    /// recipient, a staging directory, an LTO backend whose device path does
    /// not exist, an `initialized` (open) volume `VOL-Q`, and a source
    /// directory `photos` with one file. Step 0 passes; the write then stops
    /// at the device, which is not there, with the unit, snapshot and stage
    /// set made. Returns (tempdir guard, paths, conn, config, source path,
    /// device).
    fn quick_archive_fixture() -> (
        tempfile::TempDir,
        TapectlPaths,
        Connection,
        Config,
        std::path::PathBuf,
        String,
    ) {
        let tmp = tempfile::Builder::new().prefix("qa").tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = TapectlPaths::new(home);
        paths.ensure_dirs().unwrap();
        let conn = crate::db::open(&paths.db_file).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "op", None, true).unwrap();
        crate::tenant::add_tenant(&conn, &paths, "alice", None, false).unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('escrow-holder', 0, 'active')",
            [],
        )
        .unwrap();
        let holder = conn.last_insert_rowid();
        let kp = crate::crypto::keys::generate_keypair();
        queries::insert_escrow_key(
            &conn,
            holder,
            "test-escrow",
            &kp.fingerprint,
            &kp.public_key,
            None,
        )
        .unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let device = tmp
            .path()
            .join("no-such-tape")
            .to_string_lossy()
            .into_owned();
        let mut config = Config::default();
        config.staging.directory = staging.to_string_lossy().into_owned();
        config.backends.lto = vec![crate::config::LtoBackendConfig {
            name: "lto0".to_string(),
            device_tape: device.clone(),
            device_sg: "/dev/null".to_string(),
            generation: "LTO-6".to_string(),
            capacity_override: None,
            fill_ceiling: 0.92,
            enospc_buffer: "50M".to_string(),
            post_warning_bytes: None,
        }];
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('VOL-Q', 'lto', 'lto0', 'LTO-6', 1, 'initialized')",
            [],
        )
        .unwrap();

        let src = tmp.path().join("photos");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"quick archive content").unwrap();
        (tmp, paths, conn, config, src, device)
    }

    /// Issue #347 (via #359's unit worker): quick-archive's unit is created
    /// under the operator's `[defaults] checksum_mode`, like `unit init`'s.
    /// It called `unit::init_unit`, which resolves against built-in
    /// defaults, so the unit came out `mtime_size` whatever the config said.
    #[test]
    fn quick_archive_creates_its_unit_under_the_configured_checksum_mode() {
        let (_tmp, paths, conn, mut config, src, device) = quick_archive_fixture();
        config.defaults.checksum_mode = "sha256".to_string();

        let err = quick_archive(
            &conn,
            &paths,
            &config,
            src.to_str().unwrap(),
            "alice",
            "VOL-Q",
            &[],
            Some(&device),
            QuickArchiveOptions::default(),
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect_err("the drive is not there");
        assert!(
            !matches!(err, TapectlError::VolumeNotWriteTarget { .. }),
            "the volume is a write target; stopped at the write, after the unit was made: {err}"
        );
        let mode: String = conn
            .query_row("SELECT checksum_mode FROM units", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "sha256", "[defaults] checksum_mode must apply");
    }

    /// Issue #354 (b): quick-archive carries the global `--yes` to
    /// `stage_create`'s question about a staging directory that may be too
    /// small. With compression on and 1 KiB "free", the question comes
    /// before the source is read: without `--yes` a non-interactive run is
    /// refused there (`cfg(test)` makes stdin a non-terminal); with it the
    /// unit is staged and the run stops only at the write.
    #[test]
    fn quick_archive_carries_yes_to_the_staging_space_question() {
        for assume_yes in [false, true] {
            let (_tmp, paths, conn, mut config, src, device) = quick_archive_fixture();
            config.defaults.compression = "gzip".to_string();
            let _free = crate::staging::FreeSpaceOverride::set(1024);

            let err = quick_archive(
                &conn,
                &paths,
                &config,
                src.to_str().unwrap(),
                "alice",
                "VOL-Q",
                &[],
                Some(&device),
                QuickArchiveOptions::default(),
                Globals {
                    yes: assume_yes,
                    ..Globals::default()
                },
            )
            .expect_err("either refused at staging or at the write");
            let staged: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM stage_sets WHERE status = 'staged'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if assume_yes {
                assert!(
                    !err.to_string().contains("refused: non-interactive session"),
                    "--yes answered the staging question, so the run reached the write: {err}"
                );
                assert_eq!(staged, 1, "the unit was staged");
            } else {
                let msg = err.to_string();
                assert!(
                    msg.contains("refused: non-interactive session")
                        && msg.contains("re-run with --yes")
                        && msg.contains("may be too small for unit"),
                    "the staging-space consent refusal: {msg}"
                );
                assert_eq!(staged, 0, "nothing staged");
            }
        }
    }

    /// ADR-0012 item 354 (Q66): step 0 refuses a `--volume` that exists but is
    /// not a write target (sealed, retired, quarantined) before the unit,
    /// snapshot and stage set are made, in `volume write`'s own words.
    /// Positive control: an open volume passes step 0 (its unit is made; the
    /// run then stops at the missing drive).
    #[test]
    fn quick_archive_refuses_a_volume_that_is_not_a_write_target_before_creating_anything() {
        let cases: [(&str, &str, &str); 3] = [
            ("sealed", "ok", "not a write target"),
            ("retired", "ok", "not a write target"),
            ("initialized", "quarantined", "quarantined"),
        ];
        for (status, condition, _) in cases {
            let (_tmp, paths, conn, config, src, device) = quick_archive_fixture();
            conn.execute(
                "UPDATE volumes SET status = ?1, observed_condition = ?2 WHERE label = 'VOL-Q'",
                rusqlite::params![status, condition],
            )
            .unwrap();
            let err = quick_archive(
                &conn,
                &paths,
                &config,
                src.to_str().unwrap(),
                "alice",
                "VOL-Q",
                &[],
                Some(&device),
                QuickArchiveOptions::default(),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("not a write target");
            match (status, &err) {
                ("initialized", TapectlError::VolumeQuarantined { label }) => {
                    assert_eq!(label, "VOL-Q")
                }
                ("sealed" | "retired", TapectlError::VolumeNotWriteTarget { label, status: s }) => {
                    assert_eq!((label.as_str(), s.as_str()), ("VOL-Q", status))
                }
                _ => panic!("{status}/{condition}: unexpected refusal: {err:?}"),
            }
            for table in ["units", "snapshots", "stage_sets"] {
                let n: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(
                    n, 0,
                    "{status}/{condition}: no {table} row before the refusal"
                );
            }
        }

        let (_tmp, paths, conn, config, src, device) = quick_archive_fixture();
        let err = quick_archive(
            &conn,
            &paths,
            &config,
            src.to_str().unwrap(),
            "alice",
            "VOL-Q",
            &[],
            Some(&device),
            QuickArchiveOptions::default(),
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect_err("the drive is not there");
        assert!(
            !matches!(
                err,
                TapectlError::VolumeNotWriteTarget { .. } | TapectlError::VolumeQuarantined { .. }
            ),
            "an open volume passes step 0: {err:?}"
        );
        let units: i64 = conn
            .query_row("SELECT COUNT(*) FROM units", [], |r| r.get(0))
            .unwrap();
        assert_eq!(units, 1, "the open volume's run made its unit");
    }

    /// ADR-0012 item 355 (Q72, finding A1): step 0 also runs the catalog-only
    /// refusals `volume write` and `collection plan` make after the target
    /// guard (an unresolved write session, a recorded seal), so an
    /// `initialized` volume that is mid-write or recorded sealed is refused
    /// before any unit, snapshot or stage set exists. Positive control: the
    /// fixture's clean volume is not refused by them (the test above).
    #[test]
    fn quick_archive_refuses_an_interrupted_or_seal_recorded_volume_before_creating_anything() {
        for case in ["interrupted", "seal-recorded"] {
            let (_tmp, paths, conn, config, src, device) = quick_archive_fixture();
            let mut preexisting = 0;
            if case == "interrupted" {
                conn.execute_batch(
                    "INSERT INTO tenants (id, name, is_operator, status) VALUES (900, 'media', 0, 'active');
                     INSERT INTO units (id, uuid, name, tenant_id, checksum_mode, encrypt, status)
                         VALUES (900, 'u-old', 'old', 900, 'mtime_size', 1, 'active');
                     INSERT INTO snapshots (id, unit_id, version, status, source_path, file_count, total_size)
                         VALUES (900, 900, 1, 'staged', '/tmp', 1, 10);
                     INSERT INTO stage_sets (id, snapshot_id, status, slice_size) VALUES (900, 900, 'staged', 524288);
                     INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                         SELECT 900, 900, id, 'interrupted' FROM volumes WHERE label = 'VOL-Q';",
                )
                .unwrap();
                preexisting = 1;
            } else {
                conn.execute(
                    "UPDATE volumes SET sealed_at = datetime('now') WHERE label = 'VOL-Q'",
                    [],
                )
                .unwrap();
            }
            let err = quick_archive(
                &conn,
                &paths,
                &config,
                src.to_str().unwrap(),
                "alice",
                "VOL-Q",
                &[],
                Some(&device),
                QuickArchiveOptions::default(),
                Globals {
                    yes: true,
                    ..Globals::default()
                },
            )
            .expect_err("refused at step 0");
            let msg = err.to_string();
            assert!(
                msg.contains("unresolved write session") || msg.contains("RECORDS its seal"),
                "{case}: {msg}"
            );
            for table in ["units", "snapshots", "stage_sets"] {
                let n: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(
                    n, preexisting,
                    "{case}: no new {table} row before the refusal"
                );
            }
        }
    }

    /// #132: quick-archive's `--volume` must already exist, and the failure
    /// has to say so. The old message was a bare "volume not found", raised
    /// deep inside `volume_write` — after a unit, a snapshot and a staged
    /// slice set had already been created and left behind.
    #[test]
    fn a_missing_quick_archive_volume_names_the_command_that_creates_it() {
        let conn = crate::db::open_memory().unwrap();
        assert!(volume_row(&conn, "VOL-Q").unwrap().is_none());

        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('VOL-Q', 'lto', 'lto', 'LTO-6', 1, 'initialized')",
            [],
        )
        .unwrap();
        assert!(volume_row(&conn, "VOL-Q").unwrap().is_some());

        let msg =
            missing_volume_error("VOL-Q", "/dev/nst3", &known_volume_labels(&conn)).to_string();
        assert!(msg.contains("does not exist"), "{msg}");
        assert!(
            msg.contains("tapectl volume init VOL-Q --device /dev/nst3"),
            "the error must name the exact command, with the device the \
             operator actually passed:\n{msg}"
        );
        assert!(
            msg.contains("does not create one"),
            "the contract must be stated, not implied:\n{msg}"
        );
        // Issue #190: the error used to end by naming `tapectl volume list`,
        // which does not exist. Nothing lists volume labels, so the error
        // lists them itself.
        assert!(
            !msg.contains("volume list"),
            "must not name a subcommand that does not exist:\n{msg}"
        );
        assert!(
            msg.contains("VOL-Q") && msg.contains("Volumes you already have"),
            "the error must NAME the labels the archive has:\n{msg}"
        );
    }

    #[test]
    fn a_missing_volume_on_an_empty_archive_says_so_rather_than_listing_nothing() {
        let conn = crate::db::open_memory().unwrap();
        let msg =
            missing_volume_error("VOL-Q", "/dev/nst3", &known_volume_labels(&conn)).to_string();
        assert!(
            msg.contains("no volumes yet"),
            "an empty archive must say so, not print an empty list:\n{msg}"
        );
        assert!(!msg.contains("Volumes you already have"), "{msg}");
    }

    /// ADR-0012 item 352 (Q59, finding U3): a completed quick-archive follows
    /// its seal as `volume write` does. Its policy forbids release (one copy
    /// of two): staging is kept and says why, in the lines and in `--json`,
    /// and the next copy's command is named.
    #[test]
    fn a_quick_archive_whose_policy_forbids_release_keeps_staging_and_says_why() {
        use crate::staging::release::fixtures::*;
        let conn = crate::db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), 2);
        let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
        let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);

        let done = follow_the_seal(&conn, &config, &s.volumes[0]);

        assert!(s.file.exists(), "one copy of two keeps the staging");
        let (out, _) = crate::cli::volume::render_staging_release(&s.volumes[0], &done.release);
        assert!(
            out.iter()
                .any(|l| l.contains("unit testlib/alpha has 1 copy, needs 2")),
            "{out:?}"
        );
        let json = done_json("testlib/alpha", &s.volumes[0], &done);
        assert_eq!(json["status"], "completed");
        assert_eq!(json["staging_released"], false);
        assert_eq!(json["keep_staging"], false);
        assert_eq!(json["under_copied"][0]["unit"], "testlib/alpha");
        assert_eq!(json["under_copied"][0]["copy_floor"], 2);
        assert_eq!(
            json["next_command"],
            "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <location>"
        );
    }

    /// Positive control for the one above: at the copy floor the same
    /// follow-through releases the staging and names no next copy.
    #[test]
    fn a_quick_archive_at_its_copy_floor_releases_staging() {
        use crate::staging::release::fixtures::*;
        let conn = crate::db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), 1);
        let alpha = unit(&conn, tenant(&conn), "testlib/alpha");
        let s = staged_version(&conn, alpha, 1, "current", dir.path(), 1);

        let done = follow_the_seal(&conn, &config, &s.volumes[0]);

        assert!(!s.file.exists(), "the floor is met: staging is released");
        let json = done_json("testlib/alpha", &s.volumes[0], &done);
        assert_eq!(json["staging_released"], true);
        assert_eq!(json["stage_sets_released"], 1);
        assert!(json["next_command"].is_null(), "{json}");
        assert_eq!(
            crate::cli::volume::next_copy_line(done.next.as_ref().unwrap()),
            "next: nothing to do; every unit written has its policy's copies"
        );
    }
}
