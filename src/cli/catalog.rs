use std::path::PathBuf;

use clap::Subcommand;

/// Fixed tape block size, matching every other tape-reading command here.
const DEFAULT_BLOCK_SIZE: usize = 512 * 1024;
use rusqlite::{params, Connection};
use serde::Serialize;
use tabled::Tabled;

use crate::cli::Globals;
use crate::error::{Result, TapectlError};
use crate::volume::rebuild::RebuildReport;

#[derive(Subcommand, Debug)]
pub enum CatalogCommands {
    /// List files in a unit's latest snapshot
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    List {
        /// Unit name
        unit: String,
        /// Snapshot version (default: latest)
        #[arg(long)]
        version: Option<i64>,
    },

    /// Search for files by pattern, in each unit's newest version
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Search {
        /// Search pattern.
        ///
        /// Split on non-alphanumerics; each token is PREFIX-matched and all
        /// must match (AND). So "foo bar" finds paths containing a word
        /// starting with foo AND one starting with bar -- it is not a substring
        /// match, and "ar" will not find "bar".
        ///
        /// Typed as the shell has it: a name's own bytes, so a name that is not
        /// UTF-8 or has a backslash is searched as it is. The catalog holds a
        /// path escaped (`\\` for a backslash, `\xHH` for a byte outside UTF-8),
        /// and so does this command print it
        pattern: std::ffi::OsString,
        /// Limit results
        #[arg(long, default_value = "50")]
        limit: i64,
        /// Search every version of each unit, not only its newest.
        ///
        /// Search every version of each unit, not only its newest: a file
        /// is listed once per version that holds it
        #[arg(long)]
        all_versions: bool,
    },

    /// Show which volumes hold a unit
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Locate {
        /// Unit name
        unit: String,
    },

    /// Show catalog statistics.
    ///
    /// Files and Total are summed over every version that still has a file
    /// list: Files counts non-directory entries, Total counts regular-file
    /// bytes.
    ///
    /// Exit status: 0 = shown; 2 = an error; 75 = the catalog was busy.
    Stats,

    /// Reconstruct catalog rows by reading a sealed volume.
    ///
    /// The path back when the database is gone and there is no backup.
    ///
    /// A unit is its uuid. A unit on the tape whose name this catalog gives a
    /// unit of another uuid is another unit: it is refused, by name, nothing of
    /// it is recorded and no copy is counted for it, while the rest of the tape
    /// is rebuilt; the run then exits 2. Rename the catalog's unit
    /// (`tapectl unit rename`) and rebuild the tape again to record it. A
    /// unit the catalog gives another name or owner than the tape does is
    /// reported and left as it is; with none refused, the run then exits 1.
    ///
    /// A version on the tape that the catalog already holds under that number
    /// with other content, or that cannot be told from it, is not recorded
    /// and counts as no copy; the rest of the tape is rebuilt and the run
    /// exits 1. It is reported (`conflict:`), with how to read the tape, and
    /// marked: `audit` and the commands that give the volume up name it
    /// until a later rebuild of the tape finds it the same.
    ///
    /// Exit status: 0 = done; 1 = done, a unit's name or owner disagrees with
    /// the catalog's, left as it is, or a version on the tape is not the
    /// catalog's version of that number; 2 = an error or a refusal, of the
    /// tape or of one of its units; 75 = the catalog was busy.
    Rebuild {
        /// Rebuild from a sealed tape volume.
        ///
        /// Required: the only source today, named rather than implied so a
        /// later `--from-export` is additive
        #[arg(long = "from-volume", required = true)]
        from_volume: bool,
        /// Tape device (by-id path).
        ///
        /// Defaults to the only configured drive; required when more than one
        /// is configured.
        ///
        /// There is still no `/dev/nst0` fallback (ADR-0010): `/dev/nstN`
        /// numbering is not stable across reboots on a host with more than
        /// one drive, and unlike a read-only dump this command writes what
        /// it reads into the catalog — a silent wrong-device default would
        /// file one tape's contents under another's. The sole configured
        /// drive's `device_tape` is not a guess about which drive you
        /// meant; a guessed device number is. Resolve by serial through
        /// `/dev/tape/by-id/`.
        #[arg(long)]
        device: Option<String>,
        /// Operator or escrow secret key file (an age identity); repeat for several.
        ///
        /// Operator or escrow secret key file (an age identity,
        /// `AGE-SECRET-KEY-PQ-1…`); repeat for several. For this command only:
        /// never copied into the home or registered as any key, so an heir
        /// can rebuild with the escrow key alone and then restore with the
        /// same `--key`. A tenant key cannot open the operator envelope and
        /// is refused with a pointer at RESTORE.sh; a file that is not an
        /// identity is refused, naming it, before the drive is opened
        #[arg(long, required = true, value_name = "FILE")]
        key: Vec<PathBuf>,
        /// Refuse unless the tape's own label matches (a wrong-tape guard).
        ///
        /// Refuse unless the tape's own reported label matches — a
        /// wrong-tape guard, not a database lookup
        #[arg(long)]
        label: Option<String>,
        /// Tenant to file units under when no tenant envelope names their owner.
        ///
        /// Tenant to file units under when no tenant envelope on this
        /// cartridge names their owner (only reachable with a damaged or
        /// partial tape)
        #[arg(long, default_value = "recovered")]
        tenant: String,
    },
}

#[derive(Tabled, Serialize)]
struct FileRow {
    /// The real path, unprefixed (issue #236 finding 5). This used to store
    /// `"d "`/`"  "` prefixed onto the path for table display, with
    /// `serialize_trimmed` stripping only whitespace for JSON -- so a
    /// directory's JSON `path` came out as `"d subdir"`, matching nothing on
    /// tape or disk, and indistinguishable from a genuine file literally
    /// named `"d subdir"`. The prefix is now a table-only rendering,
    /// produced by `Self::display_path` from [`Self::is_directory`] below --
    /// exactly how `size`/`modified` already keep their display transform
    /// out of the serialized value.
    #[tabled(rename = "Path", display_with("Self::display_path", self))]
    path: String,
    #[tabled(rename = "Size")]
    size: String,
    /// Additive per CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b): a raw value alongside the humanised `size` display
    /// string, so a machine consumer of `--json` can get the exact byte
    /// count instead of parsing `size`'s one-decimal-rounded text back
    /// (issue #205 -- 1_234_567 and 1_240_000 both render `"1.2 MiB"`).
    /// `#[tabled(skip)]`: the table is explicitly out of scope for this
    /// fix, a human reading `catalog list` wants `size`'s `1.2 KiB`, not a
    /// second raw-bytes column.
    ///
    /// `None` for a directory row, not `Some(0)`. The `files.size_bytes`
    /// column actually stores a literal `0` for a directory (see
    /// `staging/mod.rs`'s manifest walk: `let size = if is_dir { 0 } else
    /// { meta.len() as i64 };`) -- that is a placeholder for "not
    /// measured", not a real content size, and surfacing it as `Some(0)`
    /// would make a directory indistinguishable from a genuine
    /// zero-byte file to a machine consumer. `size` already renders `"-"`
    /// for the same row for the same reason.
    #[tabled(skip)]
    size_bytes: Option<i64>,
    /// Table-only until CTO decision 2026-09-11 (architecture review C2
    /// follow-up, C2b): the raw `modified_at` column is nullable, so this
    /// carries `Option<String>` (the DB's own timestamp string, unchanged)
    /// rather than the empty-string fallback the table used internally.
    /// UTC in the table, RFC 3339 with `Z` in `--json` (ADR-0012 item 212).
    #[tabled(rename = "Modified", display_with = "display_opt_table_time")]
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    modified: Option<String>,
    #[tabled(rename = "SHA256")]
    sha256: String,
    /// Additive (issue #236 finding 5): the fact the `"d "` table prefix
    /// used to encode into `path` itself, with no way for a `--json`
    /// consumer to recover it now that `path` holds the real path.
    #[tabled(skip)]
    is_directory: bool,
}

impl FileRow {
    fn display_path(&self) -> String {
        format!(
            "{}{}",
            if self.is_directory { "d " } else { "  " },
            self.path
        )
    }
}

fn display_table_time(v: &str) -> String {
    crate::render::table_time(v)
}

fn display_opt_table_time(v: &Option<String>) -> String {
    v.as_deref()
        .map(crate::render::table_time)
        .unwrap_or_default()
}

/// `catalog list --json` shape. `modified` was table-only before CTO decision
/// 2026-09-11 (architecture review C2 follow-up, C2b) added it as `Option<String>`.
fn file_rows_to_json(rows: &[FileRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// Builds one `FileRow` from the `files` table's raw columns. Extracted
/// (issue #205) out of `Ls`'s `query_map` closure so this mapping --
/// specifically the `size`/`size_bytes` split -- is a function a test can
/// call directly, rather than something only provable by re-typing a
/// literal into the struct. That literal-only testing is exactly what let
/// #205's rounding regression through the existing JSON pin unnoticed: see
/// `pin_file_rows_json_shape`'s own doc comment.
fn file_row(
    raw_path: String,
    size: i64,
    is_dir: bool,
    modified: Option<String>,
    sha256_raw: Option<String>,
) -> FileRow {
    FileRow {
        path: raw_path,
        size: if is_dir {
            "-".into()
        } else {
            crate::util::format_bytes_binary(size)
        },
        size_bytes: if is_dir { None } else { Some(size) },
        modified,
        sha256: sha256_raw
            .map(|s| short_hash(&s))
            .unwrap_or_else(|| "(unstaged)".into()),
        is_directory: is_dir,
    }
}

#[derive(Tabled, Debug, Serialize)]
struct LocationRow {
    #[tabled(rename = "Volume")]
    volume: String,
    /// The volume's CURRENT lifecycle status (issue #57). Without this, a
    /// retired or erased volume was indistinguishable from a sealed one, so
    /// `catalog locate` could send an operator to fetch a cartridge that
    /// cannot serve a restore.
    #[tabled(rename = "Status")]
    status: String,
    /// The volume's `observed_condition` (ADR-0012's 2026-09-17 amendment,
    /// issue #242): "ok" or "quarantined". Since that amendment, a
    /// quarantined tape can still read `status = "sealed"` — a `Serviceable
    /// = NO` row whose `Status` column alone read "sealed" would be
    /// unexplained, exactly the fact-goes-invisible failure the amendment's
    /// "What follows from it" point 1 warns against.
    #[tabled(rename = "Condition")]
    condition: String,
    /// Physical whereabouts — the whole point of "locate". `volumes` has
    /// carried `location_id` since 001_initial.sql; this query never joined
    /// it, so the command answered "which volume" but not "where is it".
    #[tabled(rename = "Location")]
    location: String,
    #[tabled(rename = "Snapshot")]
    version: i64,
    #[tabled(rename = "Slices")]
    slices: i64,
    /// What of the version this volume holds (#478, ADR-0012 items 121 and
    /// 127): `whole` for a `completed` write, a copy of it; `slices F-L` for
    /// a `range` write, the run of the stage set's slices it holds, which is
    /// not a copy on its own. `Slices` above is the set's count either way.
    #[tabled(rename = "Holds")]
    holds: String,
    /// UTC in the table, RFC 3339 with `Z` in `--json` (ADR-0012 item 212).
    #[tabled(rename = "Written", display_with = "display_table_time")]
    #[serde(serialize_with = "crate::render::json_time_ser")]
    written: String,
    /// Whether this volume can actually serve a restore, per ADR-0004's
    /// eligibility rule ("a stage_set claim on a sealed, unquarantined,
    /// unretired volume"). Derived from the same
    /// `policy::coverage::eligible` predicate the destructive gates and
    /// reports use (issue #89), so `locate` can never disagree with them
    /// about whether coverage exists.
    #[tabled(rename = "Serviceable", display_with = "display_serviceable")]
    serviceable: bool,
    /// The warehouse location(s) this volume has been DEPOSITED to
    /// (ADR-0006), or empty. `locate` answers "where do I go to get this
    /// back", and for a deposited volume one of the answers is not a
    /// building. Rendered as a separate column rather than folded into
    /// `Location`, which means "where the cartridge physically sits".
    #[tabled(rename = "Warehouse", display_with = "display_warehouse")]
    #[serde(rename = "warehouse_deposits")]
    warehouse: Vec<String>,
    /// Whether the CURRENT escrow recipient can still recover this volume
    /// (#125). `locate` answers "where do I go to get this back"; for a
    /// volume staged before an escrow swap the honest answer includes "and
    /// not with the escrow key". `-` when no escrow is registered at all;
    /// `?` when the row was rebuilt from a tape that carries no recipient
    /// list (#137) — not covered, but attestable.
    ///
    /// Sourced from `policy::escrow::stage_set_coverage` with
    /// `Scope::UnitAnyVolume`: answered for EVERY volume this listing shows,
    /// retired/erased/quarantined included, because `locate` lists those on
    /// purpose (#57) and the escrow question is about bytes, not custody — a
    /// retired cartridge either opens with the escrow key or it does not.
    /// `-` therefore means exactly one thing here: no escrow recipient is
    /// registered. `?` is a rebuilt row the tape could not vouch for (#137).
    #[tabled(rename = "Escrow")]
    escrow: String,
    /// Per-copy evidence age (issue #196, closing #14's deferred amendment
    /// to #57): when this specific TAPE was last PASSED-verified, not a
    /// claim about the tape's state right now (ADR-0001: the catalog is a
    /// ledger of claims; the tape is authoritative only at contact). `None`
    /// means no passed `volume verify` is on record at all -- rendered as
    /// `"never"` in the table, distinctly from an aged `"<n>d ago"`, so a
    /// never-checked copy cannot be mistaken for a recently-checked one
    /// (git-annex-`whereis` shape: report last-known state, say so).
    ///
    /// Sourced from `policy::evidence::per_volume_verification`, NOT
    /// `remaining_coverage_evidence`: that function gates every row through
    /// `coverage::eligible`, which would silently drop the evidence for
    /// exactly the retired/quarantined/erased volumes `locate` shows on
    /// purpose (#57). This column answers "when was this medium last
    /// checked", independent of whether it still counts as a copy -- the
    /// Status/Serviceable columns already answer that question.
    ///
    /// A warehouse deposit (ADR-0006) is a different evidence class with
    /// its own `Warehouse` column above; it never populates this field,
    /// because a deposit has never been verified by tapectl and never will
    /// be -- every row here comes from a completed (or, from 1.7.0, range)
    /// tape `write` only.
    #[tabled(rename = "Verified", display_with = "display_verification_age")]
    #[serde(serialize_with = "crate::render::json_time_opt_ser")]
    last_verified: Option<String>,
}

fn display_serviceable(v: &bool) -> String {
    if *v { "yes" } else { "NO" }.to_string()
}

fn display_verification_age(v: &Option<String>) -> String {
    crate::policy::evidence::compact_age(v.as_deref(), chrono::Utc::now().naive_utc())
}

fn display_warehouse(v: &[String]) -> String {
    if v.is_empty() {
        "-".to_string()
    } else {
        v.join(",")
    }
}

/// Where a unit's completed writes live, and whether each can actually
/// serve a restore (issue #57). From 1.7.0 (#478, ADR-0012 items 121 and
/// 127) a `range` write is listed too, with the run it holds (`Holds`): a
/// spanning version's holders are its whole copies and its ranges, and a
/// restore of it reads the ranges in slice order (`volume-format-v3.md`
/// §5.3).
///
/// Extracted from the `Locate` arm so it is directly testable, mirroring the
/// `copies_rows`/`dirty_rows` split in `src/cli/report.rs` rather than
/// inventing a second shape.
///
/// `LEFT JOIN locations` is deliberate: `volumes.location_id` is nullable, so
/// a volume with no recorded location must still be listed (as `unknown`)
/// rather than silently dropping out of a command whose entire job is telling
/// the operator where to go.
///
/// Serviceability reuses `policy::coverage::eligible` — the same ADR-0004
/// predicate the destructive gates and reports use (issue #89) — so `locate`
/// cannot disagree with them about whether coverage exists. This is a
/// DIFFERENT question from the escrow marker below and deliberately keeps
/// its own source rather than routing through `policy::escrow`.
fn locate_rows(conn: &Connection, unit_id: i64) -> Result<Vec<LocationRow>> {
    let escrow = crate::db::queries::escrow_public_key(conn)?;
    let sealed = crate::policy::coverage::eligible("v");
    let sql = format!(
        "SELECT v.label, v.status, v.observed_condition, COALESCE(l.name, 'unknown'),
                s.version, ss.num_slices, w.completed_at,
                CASE WHEN {sealed} THEN 1 ELSE 0 END,
                (SELECT GROUP_CONCAT(dl.name)
                   FROM volume_deposits d
                   JOIN locations dl ON dl.id = d.location_id
                  WHERE d.volume_id = v.id),
                ss.id,
                w.status,
                (SELECT MIN(rl.slice_number) FROM write_positions rp
                   JOIN stage_slices rl ON rl.id = rp.stage_slice_id
                  WHERE rp.write_id = w.id AND rp.status = 'written'),
                (SELECT MAX(rl.slice_number) FROM write_positions rp
                   JOIN stage_slices rl ON rl.id = rp.stage_slice_id
                  WHERE rp.write_id = w.id AND rp.status = 'written')
         FROM snapshots s
         JOIN stage_sets ss ON ss.snapshot_id = s.id
         JOIN writes w ON w.stage_set_id = ss.id
         JOIN volumes v ON v.id = w.volume_id
         LEFT JOIN locations l ON l.id = v.location_id
         WHERE s.unit_id = ?1 AND {holds_w}
         ORDER BY s.version DESC, v.label",
        holds_w = crate::policy::coverage::holds_slices("w")
    );

    // The escrow marker's source: one call to `policy::escrow`, indexed by
    // `stage_set_id` rather than volume label — a volume can hold more than
    // one of this unit's stage sets bin-packed together, each with its own
    // verdict (e.g. staged before and after an escrow swap). See the
    // `escrow` field's doc comment for what a row absent from this map
    // means.
    let coverage: std::collections::HashMap<i64, crate::policy::escrow::Coverage> = match &escrow {
        Some(pk) => crate::policy::escrow::stage_set_coverage(
            conn,
            crate::policy::escrow::Scope::UnitAnyVolume(unit_id),
            pk,
        )?
        .into_iter()
        .map(|r| (r.stage_set_id, r.coverage))
        .collect(),
        None => std::collections::HashMap::new(),
    };

    // Per-copy evidence age (issue #196): one call to
    // `policy::evidence::per_volume_verification`, indexed by volume label
    // (`volumes.label` is `UNIQUE`, migration 001). Deliberately NOT
    // `remaining_coverage_evidence` -- see that field's doc comment on
    // `LocationRow` for why the eligibility-gated function would silently
    // drop evidence for exactly the retired/quarantined/erased volumes
    // this listing shows on purpose.
    let verification: std::collections::HashMap<String, Option<String>> =
        crate::policy::evidence::per_volume_verification(conn, unit_id)?
            .into_iter()
            .map(|e| (e.volume_label, e.last_verified))
            .collect();

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![unit_id], |row| {
            let volume: String = row.get(0)?;
            let serviceable: i64 = row.get(7)?;
            let stage_set_id: i64 = row.get(9)?;
            let last_verified = verification.get(&volume).cloned().flatten();
            let write_status: String = row.get(10)?;
            let holds = match (
                write_status.as_str(),
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ) {
                ("range", Some(first), Some(last)) if first == last => format!("slice {first}"),
                ("range", Some(first), Some(last)) => format!("slices {first}-{last}"),
                ("range", _, _) => "a range".to_string(),
                _ => "whole".to_string(),
            };
            Ok(LocationRow {
                status: row.get(1)?,
                condition: row.get(2)?,
                location: row.get(3)?,
                version: row.get(4)?,
                slices: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                holds,
                written: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                serviceable: serviceable == 1,
                warehouse: row
                    .get::<_, Option<String>>(8)?
                    .map(|s| s.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
                escrow: match coverage.get(&stage_set_id) {
                    None => "-".to_string(),
                    Some(crate::policy::escrow::Coverage::Covered) => "yes".to_string(),
                    Some(crate::policy::escrow::Coverage::Unknown) => "?".to_string(),
                    Some(crate::policy::escrow::Coverage::Gap(_)) => "NO".to_string(),
                },
                last_verified,
                volume,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// `catalog locate --json` shape.
fn location_rows_to_json(rows: &[LocationRow]) -> serde_json::Value {
    serde_json::to_value(rows).unwrap()
}

/// The directory `catalog rebuild` decrypts the envelopes into (issue #459
/// item 3): a fresh 0700 directory under `<home>/tmp`, removed when the
/// returned value drops — on success, on every error and on a panic.
///
/// What lands there is plaintext: each envelope's `MANIFEST.toml` (unit
/// names) and the operator's `catalog.db`, which lists every tenant's file
/// paths and names. It used to be a `tapectl-rebuild-<pid>` directory in the
/// system temp directory, a world-listable `/tmp` whose directory and files
/// were made at the umask; ADR-0012 2026-10-06 item 6 keeps file names on
/// the encrypted home device, and the write path already builds its own
/// `catalog.db` the same way ([`crate::staging::home_work_dir`]).
///
/// `tempfile` makes the directory at the umask, so it is set to 0700 here
/// too (best-effort, as the parent's is): the files inside are created at
/// the umask by the envelope reader, and the directory is what keeps them
/// from anyone else.
fn rebuild_scratch(paths: &crate::config::TapectlPaths) -> Result<tempfile::TempDir> {
    let work = crate::staging::home_work_dir(paths, ".rebuild-")?;
    crate::config::secure_path(work.path(), 0o700);
    Ok(work)
}

/// What a rebuild did about the file tables (ADR-0012 item 265, #557): the
/// stage sets that got theirs back from the operator envelope's `catalog.db`,
/// and the ones left without. Empty when there is nothing to say.
fn table_lines(report: &crate::volume::rebuild::RebuildReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.tables_restored > 0 {
        lines.push(format!(
            "  file tables: {} got theirs (and the id map) back from the operator envelope, so \
             a copy written from them carries them again",
            crate::render::plural(report.tables_restored as i64, "stage set", "stage sets")
        ));
    }
    if !report.sets_without_table.is_empty() {
        lines.push(format!(
            "  note: no file table for {} — this tape's catalog.db carried none for them. A \
             write of them is refused by name until each is staged again",
            report.sets_without_table.join(", ")
        ));
    }
    lines
}

/// Run a `catalog` command that needs no tapectl home. `catalog rebuild`
/// does (it decrypts into one) and is refused here; the binary calls
/// [`run_with_paths`], which runs every command.
pub fn run(
    conn: &Connection,
    config: &crate::config::Config,
    command: &CatalogCommands,
    globals: Globals,
) -> Result<()> {
    dispatch(conn, None, config, command, globals).map(|_| ())
}

/// Run any `catalog` command, `catalog rebuild` included, in the tapectl home
/// `paths` names, for a caller that needs no exit code ([`run_in_home`]
/// gives it).
pub fn run_with_paths(
    conn: &Connection,
    paths: &crate::config::TapectlPaths,
    config: &crate::config::Config,
    command: &CatalogCommands,
    globals: Globals,
) -> Result<()> {
    run_in_home(conn, paths, config, command, globals).map(|_| ())
}

/// [`run_with_paths`], returning the process exit code: 1 for a `catalog
/// rebuild` whose only finding is a unit whose name or owner disagrees with
/// the catalog (review 15 Q12, ADR-0012 item 365), 0 otherwise.
pub fn run_in_home(
    conn: &Connection,
    paths: &crate::config::TapectlPaths,
    config: &crate::config::Config,
    command: &CatalogCommands,
    globals: Globals,
) -> Result<i32> {
    dispatch(conn, Some(paths), config, command, globals)
}

fn dispatch(
    conn: &Connection,
    paths: Option<&crate::config::TapectlPaths>,
    config: &crate::config::Config,
    command: &CatalogCommands,
    globals: Globals,
) -> Result<i32> {
    let Globals {
        json: json_output,
        dry_run,
        ..
    } = globals;
    match command {
        CatalogCommands::List { unit, version } => {
            let unit_row = crate::db::queries::get_unit_by_name(conn, unit)?
                .ok_or_else(|| TapectlError::UnitNotFound(unit.clone()))?;

            let snapshot_id: i64 = if let Some(v) = version {
                let (id, status): (i64, String) = conn
                    .query_row(
                        "SELECT id, status FROM snapshots WHERE unit_id = ?1 AND version = ?2",
                        params![unit_row.id, v],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| {
                        crate::cli::not_found_or_db_error(e, || {
                            TapectlError::Other(format!("snapshot v{v} not found"))
                        })
                    })?;
                // Q77 (U5): a purged version's file list was removed; it
                // would read as an empty version.
                refuse_a_purged_listing(unit, *v, &status)?;
                id
            } else {
                let (id, v, status): (i64, i64, String) = conn
                    .query_row(
                        "SELECT id, version, status FROM snapshots WHERE unit_id = ?1
                         ORDER BY version DESC LIMIT 1",
                        params![unit_row.id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .map_err(|e| {
                        crate::cli::not_found_or_db_error(e, || {
                            TapectlError::Other("no snapshots found".into())
                        })
                    })?;
                // Review 15 #40 (X4-4): the newest version, picked by
                // default, is refused as Q77 refuses it by `--version`.
                refuse_a_purged_listing(unit, v, &status)?;
                id
            };

            let mut stmt = conn.prepare(&format!(
                "SELECT p.path, fv.size_bytes, fv.mtime_ns, fv.sha256, fv.kind = 0
                 FROM {} WHERE fv.snapshot_id = ?1 ORDER BY p.path",
                crate::db::files::VERSION_FILES
            ))?;
            let rows: Vec<FileRow> = stmt
                .query_map(params![snapshot_id], |row| {
                    let size: i64 = row.get(1)?;
                    let is_dir: bool = row.get(4)?;
                    Ok(file_row(
                        row.get::<_, String>(0)?,
                        size,
                        is_dir,
                        row.get::<_, Option<i64>>(2)?
                            .and_then(crate::db::files::mtime_ns_to_rfc3339),
                        crate::db::files::sha256_column(row.get(3)?),
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            if json_output {
                crate::render::print_json(&file_rows_to_json(&rows));
            } else if rows.is_empty() {
                println!("no files found");
            } else {
                println!(
                    "{}",
                    crate::render::tabled_table(&rows, crate::render::terminal_width())
                );
            }
        }

        CatalogCommands::Search {
            pattern,
            limit,
            all_versions,
        } => {
            // The query is a name's bytes as typed; the catalog keeps a path
            // escaped (§1.5; ADR-0012 item 297), so it is searched so.
            let (rows, cut) = search_page(conn, pattern, *limit, *all_versions)?;
            let pattern = crate::volume::index::escape_os(pattern);

            if json_output {
                let json: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|h| {
                        serde_json::json!({"path": h.path, "size": h.size, "unit": h.unit, "version": h.version})
                    })
                    .collect();
                crate::render::print_json(&json);
            } else if rows.is_empty() && !cut {
                println!("no files matching \"{pattern}\"");
            } else {
                for h in &rows {
                    println!(
                        "  {} v{}: {} ({})",
                        h.unit,
                        h.version,
                        h.path,
                        crate::util::format_bytes_binary(h.size)
                    );
                }
                println!("{}", search_count_line(rows.len(), cut));
            }
        }

        CatalogCommands::Locate { unit } => {
            let unit_row = crate::db::queries::get_unit_by_name(conn, unit)?
                .ok_or_else(|| TapectlError::UnitNotFound(unit.clone()))?;

            let rows = locate_rows(conn, unit_row.id)?;

            if json_output {
                crate::render::print_json(&location_rows_to_json(&rows));
            } else if rows.is_empty() {
                println!("unit \"{unit}\" not found on any volume");
            } else {
                println!(
                    "{}",
                    crate::render::tabled_table(&rows, crate::render::terminal_width())
                );
                // Say it in words too — a "NO" in a table column is easy to
                // skim past when you are about to walk to a shelf.
                let unserviceable: Vec<&str> = rows
                    .iter()
                    .filter(|r| !r.serviceable)
                    .map(|r| r.volume.as_str())
                    .collect();
                if !unserviceable.is_empty() {
                    println!(
                        "\nnote: {} cannot serve a restore in their current state \
                         (not sealed — retired, quarantined, erased, or still being written). \
                         Fetching one will not help.",
                        unserviceable.join(", ")
                    );
                }
                // ADR-0004 Tier 1 / ADR-0001: the caveat itself has to reach
                // this output, not just a doc comment (issue #196, #14's
                // deferred amendment to #57) -- git-annex's `whereis` is
                // explicit that it does not contact remotes to verify, and
                // this command is the same shape: "Verified" is the
                // catalog's last-known claim, never a live check performed
                // just now.
                println!(
                    "\nnote: \"Verified\" is this catalog's last-known record of each \
                     copy's most recent PASSED full readback (a full `volume verify`, or a \
                     write's full confirm; a quick one reads none of the copy's bytes and \
                     does not count) — not a check of the tape performed just now. \
                     \"never\" means no passed full readback is on record, not that the copy \
                     is bad; an aged value does not mean the \
                     tape has since failed. Re-run `tapectl volume verify <label>` to \
                     refresh it."
                );
            }
        }

        CatalogCommands::Rebuild {
            // ADR-0012 item 210: clap requires it (the usage shows it), so
            // the runtime check that duplicated it is gone.
            from_volume: _,
            device,
            key,
            label,
            tenant,
        } => {
            // Issue #241: a real preview would have to open the drive
            // and chain-walk the whole volume — the exact set of rows a
            // real run would insert is not known any other way.
            if dry_run {
                return Err(crate::cli::refuse_dry_run(
                    "catalog rebuild",
                    "a real preview would have to open the drive and chain-walk the whole \
                     volume to know what rows would be inserted.",
                ));
            }
            // Item 107: every `--key` is read, and a file that is not an
            // identity refused by name, before the device is resolved and
            // before the drive is touched.
            let keys = crate::crypto::keys::KeyFile::read_all(key)?;
            // LENIENT (ADR-0010): rebuild is the disaster-recovery read
            // path — the machine running it typically has keys and no
            // `drive add` yet, so the backend is optional and only names
            // the resulting volume row's `backend_name`.
            let (device, backend) = crate::config::resolve_device(config, device.as_deref())?;
            // Issue #166: refuse before the store is opened if this drive
            // cannot read the loaded medium. Proceeds silently with no
            // configured backend — this is the disaster-recovery path this
            // command exists for (ADR-0005).
            // Both of this path's MAM reads (this one and the pre-store read
            // inside `rebuild_from_volume`) are held and journalled against
            // the rebuild's contact (issue #297).
            let check = crate::tape::contact_runner::ReadCheck::check(
                conn,
                config,
                crate::tape::contact::Operation::CatalogRebuild,
                &device,
            )?;
            // Removed when `work` drops, on every path out, success or
            // failure, exactly as `RestoreScratch` does for decrypted slices
            // (#102): it holds decrypted MANIFEST/catalog.db copies.
            let paths = paths.ok_or_else(|| {
                TapectlError::Other(
                    "catalog rebuild decrypts into the tapectl home and was not given one \
                     (call it through run_with_paths)"
                        .to_string(),
                )
            })?;
            let work = rebuild_scratch(paths)?;
            let scratch = work.path().to_path_buf();
            let report = crate::volume::rebuild::rebuild_from_volume(
                conn,
                DEFAULT_BLOCK_SIZE,
                &keys,
                label.as_deref(),
                tenant,
                backend.map(|b| b.name.as_str()),
                &scratch,
                &check,
            );
            drop(work);
            let report = report?;
            // #527 (ADR-0012 item 249): a unit refused as another unit of a
            // name the catalog already gives. The rest of the tape is rebuilt
            // and committed; the run reports it whole, then ends non-zero, as
            // a batch that skipped something does (#539), so a script that
            // rebuilds tape after tape cannot read the refusal as success.
            // Review 15 Q12 (item 365): a unit whose name or owner disagrees,
            // and none refused, ends 1 instead, after the same report.
            let end = rebuild_end(&report);

            if json_output {
                let mut obj = serde_json::json!({
                        "label": report.label,
                        "uuid": report.uuid,
                        "envelopes_opened": report.envelopes_opened,
                        "volume_inserted": report.volume_inserted,
                        "tenants": report.tenants,
                        "units": report.units,
                        "snapshots": report.snapshots,
                        "stage_sets": report.stage_sets,
                        "slices": report.slices,
                        "writes": report.writes,
                        "positions": report.positions,
                        "files": report.files,
                        "had_catalog_db": report.had_catalog_db,
                        "tenants_from_catalog_db": report.tenants_from_catalog_db,
                        "receipts_from_tape": report.receipts_from_tape,
                        "attested": report.attested,
                        "key_is_escrow": report.key_is_escrow,
                        "unknown_remaining": report.unknown_remaining,
                        // Issue #236 finding 1: the three distinct arms
                        // `attest_escrow` can leave a stage set unattested
                        // on, so a consumer can tell a permanent Gap
                        // ("not_recipient") apart from a possibly-transient
                        // Unknown ("unreadable"/"unparseable") instead of
                        // reading one collapsed sentence.
                        "escrow_attest_not_recipient": report.escrow_attest_not_recipient,
                        "escrow_attest_unreadable": report.escrow_attest_unreadable,
                        "escrow_attest_unparseable": report.escrow_attest_unparseable,
                        "units_without_tenant_envelope": report.units_without_tenant_envelope,
                        "no_changes": report.is_noop(),
                        "volume_status_mismatch": report.volume_status_mismatch,
                        // Issue #165: additive, every key above unchanged.
                        "cartridge_barcode": report.cartridge_barcode,
                        "cartridge_registered": report.cartridge_registered,
                        // ADR-0012 item 226: additive.
                        "cartridge_label_taken": report.cartridge_label_taken,
                        "cartridge_bound": report.cartridge_bound,
                        "serial_learned": report.serial_learned,
                        "serial_checked": report.serial_checked,
                        "cartridge_barcode_superseded": report.cartridge_barcode_superseded,
                        "displaced": report
                            .displaced
                            .iter()
                            .map(|d| d.label.as_str())
                            .collect::<Vec<_>>(),
                        // Issue #235: the ADR-0004 impact evidence
                        // `mount_and_record` computes and `catalog rebuild`
                        // used to discard. A sibling key rather than a new
                        // shape for `displaced` above, which stays exactly
                        // the array of labels issue #165 shipped.
                        "displacements": displacements_json(&report),
                        "cartridge_retired": report.cartridge_retired,
                        "unbound_reason": report.unbound_reason,
                        // Issue #242: additive, every key above unchanged.
                        // Since the 2026-09-17 amendment a verify-quarantined
                        // row's `status` stays 'sealed', so it no longer
                        // trips `volume_status_mismatch` above -- this is
                        // the sibling that still surfaces it.
                        "volume_condition_mismatch": report.volume_condition_mismatch,
                        // Issue #305: additive. The tape's own dates, the
                        // chip's load count at write, and a found row's
                        // disagreeing seal time.
                        "written_at": report.written_at,
                        "sealed_at": report.sealed_at,
                        "load_count_at_write": report.load_count_at_write,
                        "volume_sealed_at_mismatch": report.volume_sealed_at_mismatch,
                });
                // Issue #458: additive. Whether a seal marker was read and
                // bound the front index (the row is then `sealed`, its writes
                // `completed`) or not (an unsealed tape: `initialized`,
                // writes `aborted`, not a copy), why not, and the status of
                // a row this run found rather than inserted. Added to the
                // object, not to the literal above: `json!` recurses once
                // per key and that literal is at the macro's limit.
                obj["seal_valid"] = serde_json::json!(report.unsealed_reason.is_none());
                obj["unsealed_reason"] = serde_json::json!(report.unsealed_reason);
                // #582: a seal that could not be READ is not an absent one:
                // `seal_read_failed`, and the row it inserted is
                // `quarantined`, not recorded as an unsealed tape.
                obj["recorded_as_unsealed"] = serde_json::json!(
                    report.volume_inserted
                        && report.unsealed_reason.is_some()
                        && !report.seal_read_failed
                );
                obj["seal_read_failed"] = serde_json::json!(report.seal_read_failed);
                obj["recorded_as_seal_unreadable"] =
                    serde_json::json!(report.volume_inserted && report.seal_read_failed);
                obj["found_volume_status"] = serde_json::json!(report.found_volume_status);
                // ADR-0012 item 302: additive. This run read the seal and
                // finished the record an earlier rebuild began on a seal it
                // could not read: the volume is now `sealed`.
                obj["seal_promoted"] = serde_json::json!(report.seal_promoted);
                // DI-6 and DI-7 (#613): additive. A seal marker that refuses
                // `volume write` though it did not seal the tape, and a seal
                // found where the front index plans it, not where File 0
                // points.
                obj["seal_refuses_write"] = serde_json::json!(report.seal_refuses_write);
                obj["seal_found_by_front_index"] =
                    serde_json::json!(report.seal_found_by_front_index.map(|(file0, plan)| {
                        serde_json::json!({"file0_seal_marker": file0, "front_index_seal_marker": plan})
                    }));
                // #420: additive. Where a short tape ended, the units it
                // took none of (planned and not written: no row), and what
                // was recorded of the ending on a found row.
                obj["ended_after"] = serde_json::json!(report.ended_after);
                obj["unwritten_units"] = serde_json::json!(report.unwritten_units);
                // #478: additive. The units above whose other slices are
                // planned on other tapes.
                obj["unwritten_spanning_units"] =
                    serde_json::json!(report.unwritten_spanning_units);
                obj["ended_after_recorded"] = serde_json::json!(report.ended_after_recorded);
                obj["volume_ended_after_mismatch"] =
                    serde_json::json!(report.volume_ended_after_mismatch);
                // #478 (ADR-0012 items 121, 128 and 130): additive. The
                // spannable sets this tape holds as a range, the versions this
                // run made current, and the to-do list's span half.
                obj["range_units"] = range_units_json(&report);
                obj["versions_promoted"] = serde_json::json!(report.versions_promoted);
                obj["spans_in_progress"] = spans_in_progress_json(&report);
                // Issue #451: additive. Tenant envelopes no copy of which
                // could be read, which the rebuild went on without.
                obj["unreadable_tenant_envelopes"] =
                    serde_json::json!(report.unreadable_tenant_envelopes);
                // ADR-0012 item 265 (#557): the file tables put back from the
                // operator envelope's `catalog.db`, and the stage sets still
                // without one. They replace #473's catalogue pair.
                obj["tables_restored"] = serde_json::json!(report.tables_restored);
                obj["sets_without_table"] = serde_json::json!(report.sets_without_table);
                // #418 R4: additive. The tapes this tape's cross-volume index
                // names that the catalog lacks: a to-do list, nothing added.
                obj["cross_volume_index"] = index_json(&report);
                // #527 (ADR-0012 item 249): additive. The tape's units refused
                // as other units of a name the catalog already gives.
                obj["refused_units"] = refused_units_json(&report);
                // Review 15 Q12 (SC2-1, ADR-0012 item 365): the units whose
                // catalog name or owner this tape disagrees with.
                obj["units_disagreeing"] = units_disagreeing_json(&report);
                // r33: the versions not recorded as the catalog's, each
                // marked, and the marks this run answered.
                obj["version_conflicts"] =
                    report.version_conflicts.iter().map(|c| c.json()).collect();
                obj["version_conflicts_settled"] =
                    serde_json::json!(report.version_conflicts_settled);
                let (doc, code) = rebuild_json_end(obj, end)?;
                crate::render::print_json(&doc);
                return Ok(code);
            } else {
                println!(
                    "rebuilt from volume \"{}\" (uuid {}), {} opened",
                    report.label,
                    report.uuid,
                    crate::render::plural(report.envelopes_opened as i64, "envelope", "envelopes")
                );
                // Issue #305: what the tape says about its own write, every
                // run — the dates a rebuilt row now carries.
                println!(
                    "  {}",
                    tape_dates_line(
                        report.written_at.as_deref(),
                        report.sealed_at.as_deref(),
                        report.load_count_at_write
                    )
                );
                if report.is_noop()
                    && report.refused_units.is_empty()
                    && report.version_conflicts.is_empty()
                {
                    println!("  no changes — the catalog already knew this volume");
                } else if report.is_noop() {
                    println!("  no changes");
                } else {
                    println!(
                        "  inserted: {}, {}, {}, {},",
                        crate::render::plural(report.tenants as i64, "tenant", "tenants"),
                        crate::render::plural(report.units as i64, "unit", "units"),
                        crate::render::plural(report.snapshots as i64, "snapshot", "snapshots"),
                        crate::render::plural(report.stage_sets as i64, "stage set", "stage sets")
                    );
                    println!(
                        "            {}, {}, {}, {}{}",
                        crate::render::plural(report.slices as i64, "slice", "slices"),
                        crate::render::plural(report.writes as i64, "write", "writes"),
                        crate::render::plural(report.positions as i64, "position", "positions"),
                        crate::render::plural(report.files as i64, "file row", "file rows"),
                        if report.volume_inserted {
                            ", 1 volume"
                        } else {
                            ""
                        }
                    );
                }
                // Issue #165, outside the is_noop() branch for the same
                // reason as the volume_status_mismatch warning below: an
                // idempotent second run still has a cartridge to name (or a
                // reason it has none), even when nothing new was written.
                match (&report.cartridge_barcode, &report.unbound_reason) {
                    (Some(barcode), _) if report.cartridge_registered => {
                        println!(
                            "  cartridge \"{barcode}\" registered from this tape's own \
                             identity and bound"
                        );
                        if let Some(label) = &report.cartridge_label_taken {
                            println!("{}", label_taken_note(label, barcode));
                        }
                    }
                    (Some(barcode), _) if report.cartridge_bound => {
                        println!("  bound to cartridge \"{barcode}\"");
                        if report.serial_learned {
                            println!("    medium serial learned onto cartridge \"{barcode}\"");
                        }
                    }
                    (Some(barcode), _) => {
                        println!("  already on cartridge \"{barcode}\" (unchanged)");
                    }
                    (None, Some(reason)) => {
                        println!("  warning: rebuilt unbound — {reason}");
                    }
                    (None, None) => {}
                }
                if let Some(superseded) = &report.cartridge_barcode_superseded {
                    // Issue #236 finding 3: this used to say "`--cartridge`
                    // ... was superseded", naming a flag `CatalogCommands::Rebuild`
                    // does not have. See `cartridge_supersession_note`'s doc.
                    let winner = report.cartridge_barcode.as_deref().unwrap_or("?");
                    println!("{}", cartridge_supersession_note(superseded, winner));
                }
                // Issue #235: the SAME lines `volume init` prints, from the
                // one renderer (`binding::render_displacement`, already run
                // in `volume::rebuild`). This used to print the label alone,
                // so a unit could reach ZERO copies during a rebuild — an
                // irreversible step, ungated by design (ADR-0012) — with
                // nothing saying so. ADR-0004 Tier 1 names withholding that
                // as the option it rejects.
                for d in &report.displaced {
                    for line in &d.warning {
                        println!("  {line}");
                    }
                }
                if report.cartridge_retired {
                    println!(
                        "  note: that cartridge is retired_permanent — the mount is recorded \
                         but its status was left alone (ADR-0011)"
                    );
                }
                // Issue #458, outside the is_noop() branch for the same reason
                // as the warnings below: a second run over the same unsealed
                // tape changes nothing and must say so every time.
                for line in unsealed_tape_lines(&report) {
                    println!("{line}");
                }
                for line in seal_promoted_lines(&report) {
                    println!("{line}");
                }
                // DI-7, outside the is_noop() branch for the same reason: a
                // damaged File 0 is said on every run.
                for line in seal_pointer_lines(&report) {
                    println!("{line}");
                }
                // #420, outside the is_noop() branch for the same reason: a
                // tape that ended early says so on every run.
                for line in short_tape_lines(&report) {
                    println!("{line}");
                }
                // #527, outside the is_noop() branch for the same reason: a
                // re-run refuses the same unit again and says so every time.
                for line in refused_lines(&report) {
                    println!("{line}");
                }
                for line in disagreeing_lines(&report) {
                    println!("{line}");
                }
                // r33, said on every run as a refused unit is.
                for c in &report.version_conflicts {
                    println!("  conflict: {}", c.fact());
                    println!("    {}", c.details);
                    println!("    {}", c.way_on());
                }
                for settled in &report.version_conflicts_settled {
                    println!("  settled: {settled} is the catalog's version, and is recorded");
                }
                // #478, outside the is_noop() branch for the same reason: a
                // range is a fact about the tape, said on every run.
                for line in range_lines(&report) {
                    println!("{line}");
                }
                // Outside the is_noop() branch on purpose: a second rebuild
                // onto a row that is still non-sealed is a no-op for row
                // counts and must still warn every time (issue #158). Not for
                // an unsealed tape (#458): there "not sealed" is the tape's
                // own state, said above, and "verify, then resume seals it"
                // would promise what no verify can do.
                if report.unsealed_reason.is_some() {
                    // said above
                } else if let Some(status) = report
                    .volume_status_mismatch
                    .as_ref()
                    .filter(|s| s.as_str() == "initialized")
                {
                    // #360 (ADR-0012, 2026-09-29 later): the lost-write case
                    // has a way back, and the warning names it. When the
                    // writes it attached are `aborted` (an EARLIER rebuild
                    // could not read this tape's seal, #582), there is no
                    // way back through `volume resume`, and it says so.
                    if report.found_writes_aborted {
                        println!(
                            "  warning: volume \"{}\" was already in this catalog as \"{status}\" \
                             with its writes \"aborted\" — an earlier rebuild could not read this \
                             tape's seal. The seal reads now, but the row has been changed since \
                             (a rebuild finishes only a row nothing has touched since, ADR-0012 \
                             item 302; it never edits any other row), so nothing on it counts as a \
                             copy, and `tapectl volume resume {}` will refuse it (it adopts no \
                             aborted session whose seal was never recorded). Do NOT run `volume \
                             write` on it: the tape carries a sealed volume. What works today: \
                             RESTORE.sh at tape file 2, with a tenant key or the escrow key, \
                             restores what it holds (`tapectl restore unit` finds nothing on \
                             it while its writes are \"aborted\"), \
                             `tapectl volume verify {}` checks it, and a rebuild into a catalog \
                             with no row for \"{}\" records it as sealed",
                            report.label, report.label, report.label, report.label
                        );
                    } else {
                        println!(
                        "  warning: volume \"{}\" was already in this catalog as \"{status}\", \
                         not sealed — most likely a backup taken before its write. The rebuild \
                         attached its units to that row and left the status alone; until it is \
                         sealed, nothing on it counts as a copy. Run a full `tapectl volume \
                         verify {}`, then `tapectl volume resume {}`: resume seals it when the \
                         tape holds the slices this catalog staged",
                        report.label, report.label, report.label
                    );
                    }
                } else if let Some(status) = &report.volume_status_mismatch {
                    println!(
                        "  warning: volume \"{}\" was already in this catalog as \"{status}\", \
                         not sealed — the rebuild attached its units to that row and left the \
                         status alone; until it is sealed, nothing on it counts as a copy. Run \
                         `tapectl volume verify {}` to check the tape; the status itself will \
                         not change automatically",
                        report.label, report.label
                    );
                }
                // Issue #242: the sibling warning. Since the 2026-09-17
                // amendment a verify-quarantined row's `status` stays
                // 'sealed', so the warning above never fires for it -- this
                // is the fact that would otherwise go silently invisible.
                if let Some(condition) = &report.volume_condition_mismatch {
                    println!(
                        "  warning: volume \"{}\" was already in this catalog with \
                         observed_condition \"{condition}\" — the rebuild attached its units to \
                         that row and left the condition alone; until it reads \"ok\" again, \
                         nothing on it counts as a copy. Run `tapectl volume verify {}` to check \
                         the tape; the condition itself will not change automatically",
                        report.label, report.label
                    );
                }
                if let Some(recorded) = &report.volume_sealed_at_mismatch {
                    println!(
                        "  warning: volume \"{}\" was already in this catalog sealed at \
                         {recorded}, but its seal marker says {} — the rebuild left the row's \
                         seal time alone; one of the two is not this tape's",
                        report.label,
                        report.sealed_at.as_deref().unwrap_or("?"),
                    );
                }
                for line in unreadable_envelope_lines(&report) {
                    println!("{line}");
                }
                for line in table_lines(&report) {
                    println!("{line}");
                }
                for line in index_lines(&report) {
                    println!("{line}");
                }
                for line in span_to_do_lines(&report) {
                    println!("{line}");
                }
                if !report.units_without_tenant_envelope.is_empty() {
                    println!(
                        "  note: no tenant envelope on this cartridge names the owner of {} — \
                         filed under tenant \"{}\"",
                        report.units_without_tenant_envelope.join(", "),
                        tenant
                    );
                }
                println!(
                    "  the slice hashes recorded are the tape's own claim; run \
                     `tapectl volume verify {}` to check them",
                    report.label
                );
                if report.attested > 0 {
                    println!(
                        "  attested: {} — the escrow key decrypted a slice header",
                        crate::render::plural(report.attested as i64, "stage set", "stage sets")
                    );
                }
                if report.receipts_from_tape > 0 {
                    println!(
                        "  escrow receipts: {} carried theirs on the tape",
                        crate::render::plural(
                            report.receipts_from_tape as i64,
                            "stage set",
                            "stage sets"
                        )
                    );
                }
                if report.unknown_remaining > 0 {
                    // Reachable with or without a registered escrow, so the
                    // remedy must branch on that instead of assuming the
                    // no-escrow path — `key import --escrow` is refused
                    // outright once one is registered (issue #214, finding
                    // 2-4 sibling: same trap as `escrow_identity_findings`).
                    let escrow_registered = crate::db::queries::escrow_public_key(conn)?.is_some();
                    for line in escrow_unknown_lines(&report, escrow_registered) {
                        println!("{line}");
                    }
                }
                match end {
                    RebuildEnd::Done => {}
                    RebuildEnd::Refused(err) => return Err(err),
                    RebuildEnd::Disagreeing(text) => {
                        eprintln!("warning: {text}");
                        return Ok(crate::error::EXIT_WARNING);
                    }
                }
            }
        }

        CatalogCommands::Stats => {
            let stats = catalog_stats(conn)?;
            if json_output {
                crate::render::print_json(&serde_json::json!({
                    "units": stats.units,
                    "snapshots": stats.snapshots,
                    "files": stats.files,
                    "total_size": stats.total_size,
                    "volumes": stats.volumes,
                }));
            } else {
                println!("Catalog statistics:");
                println!("  Units:     {}", stats.units);
                println!("  Snapshots: {}", stats.snapshots);
                println!(
                    "  Files:     {} (non-directory entries, every version)",
                    stats.files
                );
                println!(
                    "  Total:     {} (regular-file bytes, every version)",
                    crate::util::format_bytes_binary(stats.total_size)
                );
                println!("  Volumes:   {}", stats.volumes);
            }
        }
    }
    Ok(crate::error::EXIT_SUCCESS)
}

/// One `catalog search` hit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchHit {
    path: String,
    size: i64,
    unit: String,
    version: i64,
}

/// The FTS5 MATCH expression for `pattern`: split on non-alphanumerics, each
/// token prefix-matched, all ANDed. FTS5's default tokenizer splits paths the
/// same way, so "foo/bar" becomes `foo* bar*` and matches 'foo/bar.txt'.
/// `None` when the pattern has no token at all.
fn match_expression(pattern: &str) -> Option<String> {
    let tokens: Vec<String> = pattern
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|t| format!("{}*", t.to_lowercase()))
        .collect();
    (!tokens.is_empty()).then(|| tokens.join(" "))
}

/// [`search_rows`] for a query as typed on the command line: a name's own
/// bytes, escaped as the catalog keeps a path (§1.5; ADR-0012 item 297), so a
/// name that is not UTF-8 or has a backslash is found as it is typed.
fn search_typed(
    conn: &Connection,
    typed: &std::ffi::OsStr,
    limit: i64,
    all_versions: bool,
) -> Result<Vec<SearchHit>> {
    search_rows(
        conn,
        &crate::volume::index::escape_os(typed),
        limit,
        all_versions,
    )
}

/// Q77 (U5, item 355): a purged version's file list was removed, so it
/// would list as an empty version; `catalog list` refuses it, named, with
/// `--version` or without (review 15 #40, X4-4).
fn refuse_a_purged_listing(unit: &str, version: i64, status: &str) -> Result<()> {
    if status == "purged" {
        return Err(TapectlError::Other(format!(
            "snapshot {unit} v{version} is purged: its file list was removed, so there is \
             nothing to list"
        )));
    }
    Ok(())
}

/// [`search_typed`] cut at `limit` rows, and whether more matched (review 15
/// #24, UX1-4): one statement asking for `limit + 1`, so a cut list is never
/// read as the whole answer. A negative `limit` is SQLite's "no limit".
fn search_page(
    conn: &Connection,
    typed: &std::ffi::OsStr,
    limit: i64,
    all_versions: bool,
) -> Result<(Vec<SearchHit>, bool)> {
    if limit < 0 {
        return Ok((search_typed(conn, typed, limit, all_versions)?, false));
    }
    let mut rows = search_typed(conn, typed, limit.saturating_add(1), all_versions)?;
    let cut = rows.len() as u64 > limit as u64;
    rows.truncate(limit as usize);
    Ok((rows, cut))
}

/// `catalog search`'s closing line: the count, or that the list was cut.
fn search_count_line(shown: usize, cut: bool) -> String {
    if cut {
        format!("first {shown} shown; --limit for more")
    } else {
        crate::render::plural(shown as i64, "result", "results")
    }
}

/// `catalog search` (issue #380). By default only each unit's NEWEST version
/// is searched, the one `catalog list` lists, so a file kept unchanged through
/// ten versions is one hit, not ten; `all_versions` lists it once per
/// version. Ordered by unit, path and version, never by FTS `rank`: bm25
/// ranks every match before the LIMIT can apply, which cost seconds on a
/// large catalog and bought nothing for a path search.
///
/// `paths_fts` indexes each unit's DISTINCT paths (migration 030), so a
/// match is a path, and its versions are found by one primary-key probe of
/// `file_versions` per candidate version.
fn search_rows(
    conn: &Connection,
    pattern: &str,
    limit: i64,
    all_versions: bool,
) -> Result<Vec<SearchHit>> {
    let Some(expr) = match_expression(pattern) else {
        return Ok(Vec::new());
    };
    let versions = if all_versions {
        "s.unit_id = p.unit_id"
    } else {
        "s.id = (SELECT id FROM snapshots WHERE unit_id = p.unit_id
                 ORDER BY version DESC LIMIT 1)"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, u.name, s.version
         FROM paths_fts
         JOIN paths p ON p.id = paths_fts.rowid
         JOIN units u ON u.id = p.unit_id
         JOIN snapshots s ON {versions}
         JOIN file_versions fv ON fv.snapshot_id = s.id AND fv.path_id = p.id
         WHERE paths_fts MATCH ?1 AND fv.kind <> 0
         ORDER BY u.name, p.path, s.version
         LIMIT ?2"
    ))?;
    let rows = stmt
        .query_map(params![expr, limit], |row| {
            Ok(SearchHit {
                path: row.get(0)?,
                size: row.get(1)?,
                unit: row.get(2)?,
                version: row.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// `catalog stats`'s numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogStats {
    units: i64,
    snapshots: i64,
    files: i64,
    total_size: i64,
    volumes: i64,
}

/// `catalog stats` (issue #380): `files` and `total_size` are the sums of each
/// version's own totals (`snapshots.file_count`/`total_size`, written once by
/// `snapshot create`), not a scan of every per-file row. A purged version has
/// no file list, so it is left out, as the scan left it out. The meaning
/// moved with this: `file_count` counts non-directory entries (the scan
/// counted directories too) and `total_size` regular-file bytes (the scan
/// also added each symlink's target length).
fn catalog_stats(conn: &Connection) -> Result<CatalogStats> {
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |row| row.get(0))?) };
    let (files, total_size): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(file_count), 0), COALESCE(SUM(total_size), 0)
         FROM snapshots WHERE status <> 'purged'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(CatalogStats {
        units: count("SELECT COUNT(*) FROM units")?,
        snapshots: count("SELECT COUNT(*) FROM snapshots")?,
        files,
        total_size,
        volumes: count("SELECT COUNT(*) FROM volumes")?,
    })
}

/// The `escrow: still \`?\` (unknown) for ...` lines `catalog rebuild`
/// prints when `report.unknown_remaining > 0`, extracted out of `run`'s
/// match arm (issue #236 finding 1) so the exact wording per cause is a
/// function a test can call directly, rather than something only provable
/// by capturing stdout off a full tape rebuild.
///
/// `attest_escrow` (`volume::rebuild`) leaves a stage set unattested on
/// THREE different arms, and only one of them — the escrow key
/// demonstrably is not a recipient (`escrow_attest_not_recipient`) — is the
/// permanent Gap statement (ADR-0005/#137's `Coverage::Gap`); the other two
/// (`escrow_attest_unreadable`/`escrow_attest_unparseable`) are `Unknown`:
/// the bytes may be perfectly escrow-covered and merely unreadable or
/// unparseable at this position, a different problem with a different
/// remedy. Printing the Gap sentence for all three (the pre-#236 behavior)
/// collapsed `Unknown` into `Gap` at exactly the moment #137 invented the
/// distinction for.
fn escrow_unknown_lines(report: &RebuildReport, escrow_registered: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if !report.key_is_escrow {
        // Reachable with or without a registered escrow, so the remedy must
        // branch on that instead of assuming the no-escrow path — `key
        // import --escrow` is refused outright once one is registered
        // (issue #214, finding 2-4 sibling: same trap as
        // `escrow_identity_findings`). Both remedies name `--from-volume`
        // (issue #236 finding 3 sub-finding): `catalog rebuild` hard-refuses
        // without it (`volume::rebuild`'s pre-transaction guard), so a
        // remedy omitting it sends the operator to a command that refuses.
        if escrow_registered {
            lines.push(format!(
                "  escrow: still `?` (unknown) for {} on this volume \
                 — re-run `tapectl catalog rebuild --from-volume --key <the REGISTERED escrow \
                 secret key>` to attest them, or re-stage",
                crate::render::plural(
                    report.unknown_remaining,
                    "rebuilt stage set",
                    "rebuilt stage sets"
                )
            ));
        } else {
            lines.push(format!(
                "  escrow: still `?` (unknown) for {} on this volume \
                 — no escrow is registered in this catalog yet: register the ORIGINAL escrow \
                 public key with `tapectl key import --escrow <key>`, then re-run `tapectl \
                 catalog rebuild --from-volume --key <its secret key file>` to attest them, or \
                 re-stage",
                crate::render::plural(
                    report.unknown_remaining,
                    "rebuilt stage set",
                    "rebuilt stage sets"
                )
            ));
        }
        return lines;
    }

    if report.escrow_attest_not_recipient > 0 {
        lines.push(format!(
            "  escrow: still `?` (unknown) for {} — the escrow key is not a recipient of \
             their slices (permanent: re-running will not change this)",
            crate::render::plural(
                report.escrow_attest_not_recipient as i64,
                "rebuilt stage set",
                "rebuilt stage sets"
            )
        ));
    }
    if report.escrow_attest_unreadable > 0 {
        lines.push(format!(
            "  escrow: still `?` (unknown) for {} — their slice \
             header could not be read; the bytes may still be escrow-covered and merely \
             unreadable at this position — try `tapectl volume verify {}`, a copy on another \
             cartridge, or re-running this rebuild",
            crate::render::plural(
                report.escrow_attest_unreadable as i64,
                "rebuilt stage set",
                "rebuilt stage sets"
            ),
            report.label
        ));
    }
    if report.escrow_attest_unparseable > 0 {
        lines.push(format!(
            "  escrow: still `?` (unknown) for {} — their slice \
             header did not parse; coverage stays unknown",
            crate::render::plural(
                report.escrow_attest_unparseable as i64,
                "rebuilt stage set",
                "rebuilt stage sets"
            )
        ));
    }
    let observed = report.escrow_attest_not_recipient
        + report.escrow_attest_unreadable
        + report.escrow_attest_unparseable;
    if observed == 0 {
        // Every currently-unknown stage set predates this run's attestation
        // attempt (already reported unknown by an earlier rebuild) — there
        // was nothing new for this run to try.
        lines.push(format!(
            "  escrow: still `?` (unknown) for {} on this volume — \
             the escrow key found nothing new to attest this run",
            crate::render::plural(
                report.unknown_remaining,
                "rebuilt stage set",
                "rebuilt stage sets"
            )
        ));
    }
    lines
}

/// What `catalog rebuild` prints for a tape that sealed short (#420,
/// `volume-format-v3.md` §5.1): where it ended, the units it cut, and an
/// ending this catalog recorded differently. Empty for a full seal that
/// agrees with the catalog.
fn short_tape_lines(report: &RebuildReport) -> Vec<String> {
    let label = &report.label;
    let mut lines = Vec::new();
    if let Some(k) = report.ended_after {
        lines.push(format!(
            "  note: volume \"{label}\" is SEALED SHORT: the drive's early warning ended it \
             after tape file {k}, and every file its plan lists after that is not on it \
             (volume-format-v3.md §5.1)"
        ));
        // #478: a unit whose other slices are planned on other tapes is said
        // apart from one this tape was to hold whole. Its version restores
        // from tapes whose ranges together hold every slice, in slice order,
        // as well as from a whole copy (ADR-0012 items 101 and 131).
        let whole: Vec<&str> = report
            .unwritten_units
            .iter()
            .filter(|u| !report.unwritten_spanning_units.contains(u))
            .map(String::as_str)
            .collect();
        if !whole.is_empty() {
            lines.push(format!(
                "    planned and not written (the early end took none of it), recorded with no \
                 write and NOT a copy on this tape: {}. Each is restorable only from another \
                 tape that holds it whole; `tapectl catalog locate <UNIT>` names the ones this \
                 catalog knows",
                whole.join(", ")
            ));
        }
        if !report.unwritten_spanning_units.is_empty() {
            lines.push(format!(
                "    units whose other slices are planned on other tapes, none of their slices \
                 on this tape, recorded with no write and NOT a copy on this tape: {}. Each is \
                 restorable from another tape that holds it whole, or from tapes whose ranges \
                 together hold every slice, read in slice order; `tapectl catalog locate <UNIT>` \
                 names the holders this catalog knows",
                report.unwritten_spanning_units.join(", ")
            ));
        }
        if report.ended_after_recorded {
            lines.push(format!(
                "    the ending was recorded on the existing row of \"{label}\", so `tapectl \
                 volume verify {label}` reads the seal where the tape ended"
            ));
        }
    }
    if let Some(recorded) = &report.volume_ended_after_mismatch {
        let recorded = if recorded == "none" {
            "no early end (a full seal)".to_string()
        } else {
            format!("an end after file {recorded}")
        };
        let tape = report.ended_after.map_or_else(
            || "it sealed full".to_string(),
            |k| format!("it ended after file {k}"),
        );
        lines.push(format!(
            "  warning: this catalog records {recorded} for \"{label}\", but its seal says \
             {tape} — the rebuild left the row's ending alone; run `tapectl volume verify \
             {label}`"
        ));
    }
    lines
}

/// What `catalog rebuild` says when the tape carries no valid seal marker
/// (issue #458), in words an operator can act on in the middle of a disaster:
/// what was recorded, that it is not a copy, and what to do with the
/// cartridge. Empty for a sealed tape.
///
/// The three arms are the three things a rebuild can have done with the
/// volume row: inserted it, found it as the unsealed tape's own shape
/// (`initialized`), or found it as something the tape does not support
/// (`sealed`, or any other status the operator or an earlier command set).
/// In none of them did it edit a found row (issue #158).
fn unsealed_tape_lines(report: &RebuildReport) -> Vec<String> {
    let Some(why) = &report.unsealed_reason else {
        return Vec::new();
    };
    let label = &report.label;
    if report.seal_read_failed {
        return seal_unreadable_lines(report, why);
    }
    let mut lines = vec![format!(
        "  warning: volume \"{label}\" has NO VALID SEAL MARKER: {why}"
    )];
    match (&report.found_volume_status, report.volume_inserted) {
        (None, _) => lines.push(
            "    recorded as an unsealed volume: status \"initialized\", its writes \"aborted\" and \
             its slice positions \"pending\" — an interrupted or aborted write. It is NOT a \
             copy: nothing on it counts toward any unit's copies, in `audit` or in `report copies`."
                .to_string(),
        ),
        (Some(status), _) if status == "sealed" => lines.push(format!(
            "    this catalog already holds \"{label}\" as \"sealed\", which this tape does not \
             support, and the rebuild left that row alone; the writes it added are \"aborted\". \
             Run `tapectl volume verify {label}` to see whether the tape is the sealed one."
        )),
        (Some(status), _) => lines.push(format!(
            "    this catalog already holds \"{label}\" as \"{status}\"; the rebuild left that row \
             alone and attached the units it was missing as \"aborted\" writes. They are NOT \
             copies."
        )),
    }
    if report.seal_refuses_write {
        // DI-6 (#613): a seal marker reads on this tape and does not seal it
        // as this rebuild reads it. The write path's contact check takes it
        // for a seal all the same, so `volume write` refuses the tape
        // (ADR-0003): the way to reuse the cartridge is retire, then erase.
        lines.push(format!(
            "    A seal marker does read on this tape, so `tapectl volume write {label}` refuses \
             it (a sealed tape is never written over, ADR-0003). It may be the seal of a sealed \
             tape whose front index (file 3) or File 0 is damaged: `tapectl volume verify \
             {label}` reads the tape against its seal. What the tape holds restores with \
             RESTORE.sh at its file 2. To give the cartridge up and reuse it: retire the volume \
             (`tapectl volume retire {label}`), then run `tapectl cartridge erase`, which asks \
             for the tape's label."
        ));
        return lines;
    }
    lines.push(
        "    A full `volume verify` cannot seal it, and its slices may be missing or incomplete \
         (the envelopes and the front index are laid down before them). A verify records what \
         it finds against those slice positions, and `volume write` will not clear positions \
         that hold results: write over the tape, or retire it, before verifying it."
            .to_string(),
    );
    lines.push(format!(
        "    To reuse the cartridge: `tapectl volume write {label}` starts over from the \
         beginning of the same tape, or retire the volume (`tapectl volume retire {label}`) and \
         run `tapectl cartridge erase`. What the tape does hold restores with RESTORE.sh at its \
         file 2."
    ));
    lines
}

/// DI-7 (#613): what `catalog rebuild` says when the seal was found where
/// the front index plans it, not where File 0 points. Empty otherwise.
fn seal_pointer_lines(report: &RebuildReport) -> Vec<String> {
    let Some((file0, plan)) = report.seal_found_by_front_index else {
        return Vec::new();
    };
    vec![format!(
        "  warning: volume \"{}\": File 0 says the seal marker is file {file0}, and none \
         seals the tape there; the front index (file 3) plans it at file {plan}, where it was \
         read and binds the front index (volume-format-v3.md §1.2 rule 6). File 0 is damaged: \
         the tape was recorded as its seal says.",
        report.label
    )]
}

/// What `catalog rebuild` says when this run read the seal and finished the
/// record an earlier rebuild began on a seal it could not read (ADR-0012 item
/// 302, #582). Empty otherwise.
fn seal_promoted_lines(report: &RebuildReport) -> Vec<String> {
    if !report.seal_promoted {
        return Vec::new();
    }
    let label = &report.label;
    vec![format!(
        "  volume \"{label}\": the seal marker now reads, and this catalog's row was still the one an \
         earlier rebuild recorded when it could not read it (and nothing had changed it since), so \
         this rebuild finished that record: the volume is now \"sealed\", its quarantine is \
         cleared, its writes are \"completed\" (or \"range\") and its slice positions \"written\", \
         as a first rebuild of the sealed tape would have recorded them. It counts as a copy now \
         (not verified by a read-back: `tapectl volume verify {label}` does that)."
    )]
}

/// What `catalog rebuild` says when the seal marker could not be READ (#582):
/// not "no seal". The tape may be a sealed one the drive could not read just
/// now, so none of these lines sends the operator to write over it (ADR-0012
/// #277; ADR-0008). What was recorded, and what works.
fn seal_unreadable_lines(report: &RebuildReport, why: &str) -> Vec<String> {
    let label = &report.label;
    let mut lines = vec![format!(
        "  warning: volume \"{label}\": THE SEAL MARKER COULD NOT BE READ, which is not the \
         same as no seal: {why}"
    )];
    lines.push(
        match (&report.found_volume_status, report.volume_inserted) {
            (None, _) => {
                "    recorded as an initialized volume with its writes \"aborted\" and its slice \
             positions \"pending\", and QUARANTINED, so that `volume write` and `volume resume` \
             refuse it. It is NOT a copy yet: nothing on it counts toward any unit's copies."
                    .to_string()
            }
            (Some(status), _) => format!(
            "    this catalog already holds \"{label}\" as \"{status}\"; the rebuild left that row \
             alone and attached the units it was missing as \"aborted\" writes. They are NOT \
             copies. The row itself is not quarantined: do not write to this cartridge."
        ),
        },
    );
    lines.push(format!(
        "    The tape may carry a sealed volume. Do NOT run `volume write {label}` on it. Read it \
         again (another drive, or after cleaning this one) and run `catalog rebuild --from-volume` \
         again into this catalog: a rebuild that reads the seal cleanly finishes this record (the \
         volume `sealed`, its writes and positions a sealed tape's) while nothing has changed the \
         row since (ADR-0012 item 302). `tapectl volume verify {label}` checks \
         the tape against its own front index; it neither clears the quarantine nor seals the \
         row, in either order with the rebuild. What the tape holds restores now with RESTORE.sh at \
         tape file 2 and a tenant key or the escrow key; `tapectl restore unit` finds nothing on it \
         until a rebuild has read the seal cleanly. Only to give the tape up: `tapectl volume retire {label}`, \
         then `tapectl cartridge erase`, which asks for the tape's label."
    ));
    lines
}

/// What `catalog rebuild` says of the tape's cross-volume index (`volume-
/// format-v2.md` §1.5, #418 R4): the volumes it names that this catalog has no
/// row for, as a to-do list. Empty for a tape without an index (written before
/// 1.3.0), which is read as it always was.
///
/// It lists; it never adds. A row built from it would be one tape's claim
/// about another, and ADR-0001 has a claim about a tape wait for contact with
/// that tape.
fn index_lines(report: &RebuildReport) -> Vec<String> {
    if let Some(why) = &report.index_problem {
        return vec![format!(
            "  note: this tape's cross-volume index could not be used ({why}); the rebuild \
             above is complete without it"
        )];
    }
    if report.index_volumes_missing.is_empty() {
        return vec![
            "  cross-volume index: names no other volume that this catalog lacks".to_string(),
        ];
    }
    let n = report.index_volumes_missing.len();
    let mut lines = vec![format!(
        "  cross-volume index: this tape names {} this catalog has no row for. Nothing was added from it (a tape's claim about another tape needs that tape); \
         load each and run `tapectl catalog rebuild --from-volume --key <key>`:",
        crate::render::plural(n as i64, "other volume", "other volumes")
    )];
    for v in &report.index_volumes_missing {
        let mut facts = vec![format!("uuid {}", v.uuid)];
        if !v.cartridge_serial.is_empty() {
            facts.push(format!("cartridge serial {}", v.cartridge_serial));
        }
        if !v.generation.is_empty() {
            facts.push(v.generation.clone());
        }
        facts.push(if v.sealed_at.is_empty() {
            v.state.clone()
        } else {
            format!("{} {}", v.state, v.sealed_at)
        });
        lines.push(format!("    {}  ({})", v.label, facts.join("; ")));
        for u in &v.units {
            let versions = u
                .versions
                .iter()
                .map(|n| format!("v{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            let owner = if u.tenant.is_empty() {
                String::new()
            } else {
                format!("{}: ", u.tenant)
            };
            lines.push(format!("      {owner}{} {versions}", u.unit));
        }
    }
    lines
}

/// What `catalog rebuild` says of the tape's units it refused (ADR-0012 item
/// 249, #527): each is another unit of a name the catalog already gives, so
/// nothing of it was recorded and it counts as no copy. Empty when none was.
fn refused_lines(report: &RebuildReport) -> Vec<String> {
    if report.refused_units.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "  refused: {} on this tape {} the name of a catalog unit with another uuid; the rest \
         of the tape was rebuilt",
        crate::render::plural(report.refused_units.len() as i64, "unit", "units"),
        if report.refused_units.len() == 1 {
            "has"
        } else {
            "have"
        }
    )];
    for r in &report.refused_units {
        lines.push(format!("    {}", r.describe()));
    }
    lines
}

/// [`refused_lines`] for `--json`: one object per refused unit, with both
/// uuids and why.
fn refused_units_json(report: &RebuildReport) -> serde_json::Value {
    serde_json::json!(report
        .refused_units
        .iter()
        .map(|r| serde_json::json!({
            "unit": r.unit,
            "version": r.version,
            "tape_uuid": r.tape_uuid,
            "catalog_uuid": r.catalog_uuid,
            "reason": r.describe(),
        }))
        .collect::<Vec<_>>())
}

/// What `catalog rebuild` says of the tape's units whose catalog name or
/// owner it disagrees with (review 15 Q12, SC2-1, ADR-0012 item 365).
fn disagreeing_lines(report: &RebuildReport) -> Vec<String> {
    if report.units_disagreeing.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "  disagrees: {} on this tape {} another name or owner than the catalog gives; the \
         catalog was left as it is",
        crate::render::plural(report.units_disagreeing.len() as i64, "unit", "units"),
        if report.units_disagreeing.len() == 1 {
            "has"
        } else {
            "have"
        }
    )];
    for d in &report.units_disagreeing {
        lines.push(format!("    {}", d.describe()));
    }
    lines
}

/// [`disagreeing_lines`] for `--json`: one object per unit, both sides.
fn units_disagreeing_json(report: &RebuildReport) -> serde_json::Value {
    serde_json::json!(report
        .units_disagreeing
        .iter()
        .map(|d| serde_json::json!({
            "unit_uuid": d.uuid,
            "version": d.version,
            "catalog_name": d.catalog_name,
            "tape_name": d.tape_name,
            "catalog_tenant": d.catalog_tenant,
            "tape_tenant": d.tape_tenant,
            "reason": d.describe(),
        }))
        .collect::<Vec<_>>())
}

/// How a rebuild ends once its report is out.
enum RebuildEnd {
    /// Exit 0.
    Done,
    /// A unit refused (#527): the error, exit 2.
    Refused(TapectlError),
    /// A unit whose name or owner disagrees, none refused (review 15 Q12,
    /// ADR-0012 item 365): the text, exit 1, the catalog left as it is.
    Disagreeing(String),
}

fn rebuild_end(report: &RebuildReport) -> RebuildEnd {
    if let Some(err) = refused_error(report) {
        return RebuildEnd::Refused(err);
    }
    // r33 ruling 2: exit 1, with whatever disagrees.
    let mut texts: Vec<String> = disagreeing_text(report).into_iter().collect();
    if !report.version_conflicts.is_empty() {
        let names: Vec<String> = report
            .version_conflicts
            .iter()
            .map(|c| format!("{} v{} ({})", c.unit, c.version, c.verdict))
            .collect();
        texts.push(format!(
            "{} on this tape {} not the catalog's version of that number: {}; each is \
             marked, and `tapectl audit` names it until it is settled",
            crate::render::plural(names.len() as i64, "version", "versions"),
            if names.len() == 1 { "is" } else { "are" },
            names.join(", ")
        ));
    }
    if texts.is_empty() {
        RebuildEnd::Done
    } else {
        RebuildEnd::Disagreeing(texts.join("; "))
    }
}

/// What `catalog rebuild --json` prints, and the code it exits with: the
/// report and 0 when done; the report and 1 when a unit only disagrees, as
/// every other exit-1 command ends (done, with warnings: the report carries
/// `units_disagreeing`, and no `error` key, r25-delta catalog-staging-3),
/// its text on stderr; a refusal is the error, its document carrying the
/// report (exit 2).
fn rebuild_json_end(obj: serde_json::Value, end: RebuildEnd) -> Result<(serde_json::Value, i32)> {
    match end {
        RebuildEnd::Done => Ok((obj, crate::error::EXIT_SUCCESS)),
        RebuildEnd::Refused(err) => Err(TapectlError::with_json(obj, err)),
        RebuildEnd::Disagreeing(text) => {
            eprintln!("warning: {text}");
            Ok((obj, crate::error::EXIT_WARNING))
        }
    }
}

/// What a rebuild ends saying when a unit disagrees and none was refused
/// (review 15 Q12): exit 1, after the report.
fn disagreeing_text(report: &RebuildReport) -> Option<String> {
    if report.units_disagreeing.is_empty() {
        return None;
    }
    let names: Vec<&str> = report
        .units_disagreeing
        .iter()
        .map(|d| d.catalog_name.as_str())
        .collect();
    Some(format!(
        "{} on this tape {} another name or owner than the catalog gives, and the catalog \
         was left as it is: {}; settle each by hand (`tapectl unit rename`, `tapectl tenant \
         reassign`) once you know which tape is newer",
        crate::render::plural(names.len() as i64, "unit", "units"),
        if names.len() == 1 { "has" } else { "have" },
        names.join(", ")
    ))
}

/// The error a rebuild that refused a unit ends with (#527): it names each
/// refused unit, after the report has said the rest.
fn refused_error(report: &RebuildReport) -> Option<TapectlError> {
    if report.refused_units.is_empty() {
        return None;
    }
    let names: Vec<String> = report
        .refused_units
        .iter()
        .map(|r| format!("{} v{}", r.unit, r.version))
        .collect();
    Some(TapectlError::Other(format!(
        "{} refused, another unit of a name this catalog already gives, and not counted as \
         a copy: {}; rename the catalog's unit (`tapectl unit rename`) and run the rebuild \
         again to record it",
        crate::render::plural(names.len() as i64, "unit was", "units were"),
        names.join(", ")
    )))
}

/// What `catalog rebuild` says of the spannable sets on the tape (#478,
/// ADR-0012 items 121 and 128; `volume-format-v3.md` §5.3): each one the tape
/// holds as a range, with its run, and each version the run made current.
/// Not under the short-seal lines: a range can end a tape that sealed full
/// (the tail of a span). Empty for a tape with no spannable set.
fn range_lines(report: &RebuildReport) -> Vec<String> {
    let mut lines = Vec::new();
    if !report.range_units.is_empty() {
        let ranges: Vec<String> = report.range_units.iter().map(|r| r.describe()).collect();
        lines.push(format!(
            "  note: volume \"{}\" holds a RANGE of each of these spanning units, not the \
             whole of it: {}. Recorded \"range\": a range is not a copy on its own, its slices \
             count one by one, and a restore needs the unit's other slices from the tapes \
             that hold them (volume-format-v3.md §5.3)",
            report.label,
            ranges.join(", ")
        ));
    }
    if !report.versions_promoted.is_empty() {
        lines.push(format!(
            "  made current: {} — with this tape, every slice of each is on a sealed volume \
             (ADR-0012 item 128)",
            report.versions_promoted.join(", ")
        ));
    }
    if !report.facts_filled.is_empty() {
        lines.push(format!(
            "  filled in: {} — what this tape records of each and the catalog did not (when it \
             was taken or staged, what it left out)",
            report.facts_filled.join(", ")
        ));
    }
    lines
}

/// The to-do list's span half (#478, ADR-0012 item 130; `volume-format-v3.md`
/// §1.5): each spanning version some slices of which are on no tape this
/// catalog records, the slices, and the tapes this tape's index names for
/// them. Like [`index_lines`], it lists and never adds. Empty when every
/// spanning version on the tape is whole somewhere in the catalog.
fn span_to_do_lines(report: &RebuildReport) -> Vec<String> {
    if report.spans_in_progress.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "  spans in progress: these versions are spread over several tapes, and some of their \
         slices are on no tape this catalog records. Each stays staged, reading 0 copies, until \
         those slices' tapes are rebuilt too (ADR-0012 items 128 and 130):"
            .to_string(),
    ];
    for span in &report.spans_in_progress {
        lines.push(format!(
            "    {} v{}: {} of {} on no tape this catalog records",
            span.unit,
            span.version,
            span.describe_missing(),
            span.num_slices
        ));
        if span.holders.is_empty() {
            lines.push(
                "      this tape's index names no tape holding them (a tape never names one \
                 written after it): the newest tape of the unit's span names the others"
                    .to_string(),
            );
        } else {
            let holders: Vec<String> = span
                .holders
                .iter()
                .map(|h| {
                    if h.cartridge_serial.is_empty() {
                        h.describe()
                    } else {
                        format!("{}, cartridge serial {}", h.describe(), h.cartridge_serial)
                    }
                })
                .collect();
            lines.push(format!(
                "      this tape's index names: {}; load each and run `tapectl catalog rebuild \
                 --from-volume --key <key>`",
                holders.join("; ")
            ));
        }
    }
    lines
}

/// [`range_lines`]' ranges for `--json`, under `range_units`.
fn range_units_json(report: &RebuildReport) -> serde_json::Value {
    serde_json::json!(report
        .range_units
        .iter()
        .map(|r| serde_json::json!({
            "unit": r.unit,
            "version": r.version,
            "first_slice": r.first_slice,
            "last_slice": r.last_slice,
            "num_slices": r.num_slices,
        }))
        .collect::<Vec<_>>())
}

/// [`span_to_do_lines`] for `--json`, under `spans_in_progress`.
fn spans_in_progress_json(report: &RebuildReport) -> serde_json::Value {
    serde_json::json!(report
        .spans_in_progress
        .iter()
        .map(|s| serde_json::json!({
            "unit": s.unit,
            "version": s.version,
            "num_slices": s.num_slices,
            "missing_slices": s.missing,
            "holders": s.holders.iter().map(|h| serde_json::json!({
                "label": h.label,
                "uuid": h.uuid,
                "cartridge_serial": h.cartridge_serial,
                "state": h.state,
                "first_slice": h.first_slice,
                "last_slice": h.last_slice,
            })).collect::<Vec<_>>(),
        }))
        .collect::<Vec<_>>())
}

/// [`index_lines`] for `--json`: one object under `cross_volume_index`.
fn index_json(report: &RebuildReport) -> serde_json::Value {
    serde_json::json!({
        "present": report.had_index,
        "problem": report.index_problem,
        "volumes_missing": report.index_volumes_missing.iter().map(|v| serde_json::json!({
            "label": v.label,
            "uuid": v.uuid,
            "cartridge_serial": v.cartridge_serial,
            "generation": v.generation,
            "state": v.state,
            "sealed_at": v.sealed_at,
            "units": v.units.iter().map(|u| serde_json::json!({
                "tenant": u.tenant,
                "unit": u.unit,
                "versions": u.versions,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// What `catalog rebuild` says when it went on without tenant envelopes that
/// no copy of could be read (issue #451): which, that nothing the catalog
/// needed was lost, and the two things still worth doing. Empty when every
/// envelope read.
fn unreadable_envelope_lines(report: &RebuildReport) -> Vec<String> {
    if report.unreadable_tenant_envelopes.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "  warning: {} on volume \"{}\" could not be read from any copy:",
        crate::render::plural(
            report.unreadable_tenant_envelopes.len() as i64,
            "tenant envelope",
            "tenant envelopes"
        ),
        report.label
    )];
    lines.extend(
        report
            .unreadable_tenant_envelopes
            .iter()
            .map(|e| format!("    {e}")),
    );
    lines.push(
        "    The rebuild went on without them: this tape's catalog.db names every unit's owner, \
         so every unit was recorded."
            .to_string(),
    );
    lines.push(
        "    What those envelopes alone held is not restorable from here: restore with \
         RESTORE.sh (tape file 2) and the owner's key or the escrow key, which opens whatever \
         still reads, or use another copy of this cartridge."
            .to_string(),
    );
    lines
}

/// The `note: ...` line `catalog rebuild` prints when this tape's File 0
/// named one cartridge but the medium's own serial matched a DIFFERENT
/// registered cartridge (ADR-0012's "the loaded tape *is* that other
/// cartridge"), extracted (issue #236 finding 3) so the exact wording is
/// directly assertable.
///
/// `CatalogCommands::Rebuild` (above) has no `--cartridge` flag — only
/// `--from-volume`/`--device`/`--key`/`--label`/`--tenant` — so this note
/// must never name one; `superseded` is File 0's own recorded barcode (an
/// operator claim from write time, never something an operator typed on
/// this command), not something a flag supplied.
fn cartridge_supersession_note(superseded: &str, winner: &str) -> String {
    format!(
        "  note: this tape's File 0 names cartridge \"{superseded}\", but the medium's own \
         serial matches registered cartridge \"{winner}\" — the serial wins (ADR-0012); the \
         mount was recorded against \"{winner}\""
    )
}

/// The `note: ...` line `catalog rebuild` prints when the cartridge it
/// registered would have taken File 0's volume label as its barcode
/// (ADR-0012 item 226) but another cartridge already wears that label: this
/// one keeps its chip serial (`placeholder`) as its barcode until its
/// sticker's text is given with `cartridge relabel`.
fn label_taken_note(label: &str, placeholder: &str) -> String {
    format!(
        "  note: the volume label \"{label}\" is already another cartridge's barcode, so this \
         cartridge keeps its chip serial \"{placeholder}\" as its barcode; give it its \
         sticker's text with `tapectl cartridge relabel {placeholder} <barcode>`"
    )
}

/// `catalog rebuild`'s line about the tape's own write (issue #305): when
/// it was written (File 0's `created_at`, the plan time), when it was
/// sealed, and the chip's load count then. Each absent fact is named as
/// unknown, never left out, so "the tape does not say" reads differently
/// from "the rebuild did not look".
fn tape_dates_line(
    written_at: Option<&str>,
    sealed_at: Option<&str>,
    load_count_at_write: Option<i64>,
) -> String {
    format!(
        "on tape: written {} UTC, sealed {}, chip load count at write {}",
        written_at.unwrap_or("(unknown — File 0 has no created_at)"),
        sealed_at
            .map(|s| format!("{s} UTC"))
            .unwrap_or_else(|| "(unknown — no valid seal marker)".to_string()),
        load_count_at_write
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
    )
}

/// First 12 characters of a hash, elided — or the whole thing when it is
/// shorter than that.
///
/// Issue #110: this was `&s[..12]`, which PANICS on a string shorter than 12
/// bytes (and, in general, on a byte index that falls mid-UTF-8). Hashes are
/// hex so length is the live risk, and a truncated or hand-edited row should
/// never crash a read-only listing.
fn short_hash(s: &str) -> String {
    match s.get(..12) {
        Some(head) => format!("{head}..."),
        None => s.to_string(),
    }
}

/// `catalog rebuild --json`'s `displacements` array (issue #235): one object
/// per displaced volume, carrying the ADR-0004 impact evidence the text
/// rendering names.
///
/// A function rather than an inline `json!` block so the JSON path is
/// testable without a device — the text path already is, through
/// `RebuildReport::displaced[..].warning`. Both read the same
/// `report.displaced`, which is the point of issue #235.
fn displacements_json(report: &crate::volume::rebuild::RebuildReport) -> serde_json::Value {
    serde_json::Value::Array(
        report
            .displaced
            .iter()
            .map(|d| {
                serde_json::json!({
                    "label": d.label,
                    "units": d.units.iter().map(|u| serde_json::json!({
                        "unit": u.unit_name,
                        "status": u.unit_status,
                        "other_copies": u.other_copies,
                    })).collect::<Vec<_>>(),
                    // Denormalised on purpose: the one fact ADR-0004 Tier 1
                    // is about should not need a filter to find.
                    "zero_copy_units": d.zero_copy_units(),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    /// Issue #459 item 3: the rebuild's decrypted scratch is a 0700 directory
    /// under `<home>/tmp`, which is itself 0700 and gone when the work ends.
    #[test]
    fn the_rebuild_scratch_is_a_private_directory_under_the_home() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = tempfile::tempdir().unwrap();
        let paths = crate::config::TapectlPaths::new(tmp.path().join(".tapectl"));
        let work = super::rebuild_scratch(&paths).unwrap();

        let home_tmp = paths.home.join("tmp");
        assert_eq!(work.path().parent(), Some(home_tmp.as_path()));
        assert_eq!(mode(work.path()), 0o700, "decrypted file names live here");
        assert_eq!(mode(&home_tmp), 0o700);
        let path = work.path().to_path_buf();
        drop(work);
        assert!(!path.exists(), "removed when the rebuild ends");
    }

    /// ... and the rebuild arm uses it: a source pin, because the arm needs a
    /// drive to run. The old spelling is the pin's negative control.
    #[test]
    fn the_rebuild_arm_takes_its_scratch_from_the_home_not_the_system_temp_directory() {
        const SRC: &str = include_str!("catalog.rs");
        let prod = crate::source_walk::production_text(SRC);
        assert!(
            prod.len() < SRC.len(),
            "positive control: production half separated"
        );
        assert!(
            prod.contains("rebuild_scratch(paths)?"),
            "the arm calls the helper"
        );
        assert!(
            !prod.contains("temp_dir()"),
            "a decrypted catalog.db goes under <home>/tmp, never the system temp directory"
        );
    }

    /// Issue #451: the rebuild says which tenant envelopes it went on
    /// without, and that no unit was lost; it says nothing when all read.
    #[test]
    fn a_rebuild_that_went_on_without_a_tenant_envelope_says_so() {
        use crate::volume::rebuild::RebuildReport;
        let clean = RebuildReport::default();
        assert!(super::unreadable_envelope_lines(&clean).is_empty());
        let report = RebuildReport {
            label: "L6-0009".to_string(),
            unreadable_tenant_envelopes: vec![
                "tenant_envelope at position 4 (backup copy at position 8 too): damaged"
                    .to_string(),
            ],
            ..Default::default()
        };
        let text = super::unreadable_envelope_lines(&report).join("\n");
        assert!(text.contains("1 tenant envelope on"), "{text}");
        assert!(text.contains("position 4"), "{text}");
        assert!(text.contains("every unit was recorded"), "{text}");
        assert!(text.contains("RESTORE.sh"), "{text}");
    }

    /// #527 (ADR-0012 item 249): a refused unit is said in the text, in
    /// `--json` with both uuids, and as the error the run ends with; nothing
    /// is said when none was refused.
    #[test]
    fn a_rebuild_that_refused_a_unit_says_so_and_ends_non_zero() {
        use crate::volume::rebuild::{RebuildReport, RefusedUnit};
        let clean = RebuildReport::default();
        assert!(super::refused_lines(&clean).is_empty());
        assert_eq!(super::refused_units_json(&clean), serde_json::json!([]));
        assert!(super::refused_error(&clean).is_none());

        let report = RebuildReport {
            refused_units: vec![RefusedUnit {
                unit: "photos/2019".to_string(),
                version: 7,
                tape_uuid: "tape-uuid".to_string(),
                catalog_uuid: "catalog-uuid".to_string(),
            }],
            ..Default::default()
        };
        let text = super::refused_lines(&report).join("\n");
        assert!(text.contains("refused: 1 unit on this tape has"), "{text}");
        assert!(text.contains("the rest of the tape was rebuilt"), "{text}");
        assert!(
            text.contains("tape-uuid") && text.contains("catalog-uuid"),
            "{text}"
        );
        assert!(
            text.contains("tapectl unit rename photos/2019 <new name>"),
            "{text}"
        );
        let json = super::refused_units_json(&report);
        assert_eq!(json[0]["unit"], "photos/2019");
        assert_eq!(json[0]["version"], 7);
        assert_eq!(json[0]["tape_uuid"], "tape-uuid");
        assert_eq!(json[0]["catalog_uuid"], "catalog-uuid");
        let err = super::refused_error(&report).unwrap().to_string();
        assert!(err.contains("photos/2019 v7"), "{err}");
    }

    /// Review 15 Q12 (ADR-0012 item 365; r24-delta staging-audit-1): a
    /// rebuild whose only finding is a unit whose name or owner disagrees
    /// exits 1, the report out and the catalog left as it is; a refused unit
    /// still exits 2, and a clean run 0. Under `--json` the exit-1 document
    /// is the plain report, `units_disagreeing` in it and no `error` key, as
    /// every other exit-1 command prints (r25-delta catalog-staging-3).
    #[test]
    fn a_rebuild_that_only_disagrees_exits_1_and_a_refusal_2() {
        use crate::volume::rebuild::{DisagreeingUnit, RebuildReport, RefusedUnit};
        let disagreeing = DisagreeingUnit {
            uuid: "u-uuid".to_string(),
            version: 3,
            catalog_name: "photos/2019".to_string(),
            tape_name: "photos/old".to_string(),
            catalog_tenant: "op".to_string(),
            tape_tenant: None,
        };
        let refused = RefusedUnit {
            unit: "music".to_string(),
            version: 1,
            tape_uuid: "t".to_string(),
            catalog_uuid: "c".to_string(),
        };
        let json_end = |report: &RebuildReport| {
            let obj = serde_json::json!({
                "label": "L8-0002",
                "units_disagreeing": super::units_disagreeing_json(report),
            });
            super::rebuild_json_end(obj, super::rebuild_end(report))
        };
        let (doc, code) = json_end(&RebuildReport::default()).unwrap();
        assert_eq!(code, crate::error::EXIT_SUCCESS);
        assert!(doc.get("error").is_none(), "{doc}");
        let only_disagrees = RebuildReport {
            units_disagreeing: vec![disagreeing.clone()],
            ..Default::default()
        };
        let (doc, code) = json_end(&only_disagrees).unwrap();
        assert_eq!(code, crate::error::EXIT_WARNING);
        assert!(
            doc.get("error").is_none() && doc.get("exit_code").is_none(),
            "the plain report: {doc}"
        );
        assert_eq!(doc["label"], "L8-0002", "{doc}");
        assert_eq!(doc["units_disagreeing"][0]["unit_uuid"], "u-uuid", "{doc}");
        let both = RebuildReport {
            units_disagreeing: vec![disagreeing],
            refused_units: vec![refused],
            ..Default::default()
        };
        // A refusal is the error (exit 2), its document carrying the report.
        let err = json_end(&both).unwrap_err().to_string();
        assert!(err.contains("music v1"), "{err}");
    }

    /// #418 R4: the rebuild lists the volumes the tape's cross-volume index
    /// names that the catalog lacks, in the human report and in `--json`,
    /// and says nothing of an index a tape does not have.
    #[test]
    fn the_rebuild_reports_the_volumes_the_index_names_as_a_to_do_list() {
        use crate::volume::rebuild::{IndexedUnit, IndexedVolume, RebuildReport};
        let known = RebuildReport {
            had_index: true,
            ..Default::default()
        };
        let text = super::index_lines(&known).join("\n");
        assert!(
            text.contains("names no other volume that this catalog lacks"),
            "{text}"
        );

        let report = RebuildReport {
            had_index: true,
            index_volumes_missing: vec![IndexedVolume {
                label: "L6-0002".to_string(),
                uuid: "5e6f7a8b-0000-4000-8000-000000000002".to_string(),
                cartridge_serial: "HUM12345".to_string(),
                generation: "LTO-6".to_string(),
                state: "quarantined".to_string(),
                sealed_at: "2026-10-14T09:08:07Z".to_string(),
                units: vec![IndexedUnit {
                    tenant: "alpha".to_string(),
                    unit: "photos/2019".to_string(),
                    versions: vec![1, 2],
                }],
            }],
            ..Default::default()
        };
        let text = super::index_lines(&report).join("\n");
        assert!(
            text.contains("names 1 other volume this catalog has no row for"),
            "{text}"
        );
        assert!(text.contains("Nothing was added from it"), "{text}");
        assert!(
            text.contains("tapectl catalog rebuild --from-volume --key <key>"),
            "{text}"
        );
        assert!(text.contains("L6-0002"), "{text}");
        assert!(
            text.contains("uuid 5e6f7a8b-0000-4000-8000-000000000002"),
            "{text}"
        );
        assert!(text.contains("cartridge serial HUM12345"), "{text}");
        assert!(text.contains("LTO-6"), "{text}");
        assert!(text.contains("quarantined 2026-10-14T09:08:07Z"), "{text}");
        assert!(text.contains("alpha: photos/2019 v1, v2"), "{text}");

        let json = super::index_json(&report);
        assert_eq!(json["present"], true);
        assert_eq!(json["problem"], serde_json::Value::Null);
        let v = &json["volumes_missing"][0];
        assert_eq!(v["label"], "L6-0002");
        assert_eq!(v["cartridge_serial"], "HUM12345");
        assert_eq!(v["state"], "quarantined");
        assert_eq!(v["units"][0]["unit"], "photos/2019");
        assert_eq!(v["units"][0]["versions"], serde_json::json!([1, 2]));

        let broken = RebuildReport {
            had_index: true,
            index_problem: Some("units.tsv: the header has no `volume` column".to_string()),
            ..Default::default()
        };
        let text = super::index_lines(&broken).join("\n");
        assert!(text.contains("could not be used"), "{text}");
        assert!(text.contains("no `volume` column"), "{text}");
        assert_eq!(
            super::index_json(&broken)["problem"],
            "units.tsv: the header has no `volume` column"
        );
    }

    /// #420: a tape that sealed short says where it ended and names the units
    /// it took none of as not copies; a full seal that agrees says nothing; a
    /// row whose recorded ending disagrees is warned about either way.
    #[test]
    fn a_short_tape_is_named_with_its_unwritten_units() {
        use crate::volume::rebuild::RebuildReport;
        let full = RebuildReport {
            label: "L6-0042".to_string(),
            ..Default::default()
        };
        assert!(super::short_tape_lines(&full).is_empty());

        let short = RebuildReport {
            label: "L6-0042".to_string(),
            ended_after: Some(17),
            unwritten_units: vec!["bravo v1".to_string(), "charlie v1".to_string()],
            ended_after_recorded: true,
            ..Default::default()
        };
        let text = super::short_tape_lines(&short).join("\n");
        assert!(text.contains("SEALED SHORT"), "{text}");
        assert!(text.contains("after tape file 17"), "{text}");
        assert!(text.contains("bravo v1, charlie v1"), "{text}");
        assert!(text.contains("NOT a copy"), "{text}");
        assert!(text.contains("tapectl volume verify L6-0042"), "{text}");
        assert!(text.contains("tapectl catalog locate <UNIT>"), "{text}");
        assert!(!text.contains("warning:"), "{text}");

        // #478: a unit whose other slices are on other tapes is not said to
        // need a whole copy; one the tape was to hold whole still is.
        let spanning = RebuildReport {
            label: "L6-0042".to_string(),
            ended_after: Some(17),
            unwritten_units: vec!["bravo v1".to_string(), "video v2".to_string()],
            unwritten_spanning_units: vec!["video v2".to_string()],
            ..Default::default()
        };
        let lines = super::short_tape_lines(&spanning);
        let whole = lines
            .iter()
            .find(|l| l.contains("restorable only from another tape that holds it whole"))
            .expect("the whole unit's line");
        assert!(
            whole.contains("bravo v1") && !whole.contains("video v2"),
            "{whole}"
        );
        let span = lines
            .iter()
            .find(|l| l.contains("units whose other slices are planned on other tapes"))
            .expect("the spanning unit's line");
        assert!(
            span.contains("video v2") && !span.contains("bravo v1"),
            "{span}"
        );
        assert!(span.contains("ranges together hold every slice"), "{span}");
        assert!(span.contains("NOT a copy"), "{span}");
        assert!(!span.contains("only from"), "{span}");
        let only_spanning = RebuildReport {
            label: "L6-0042".to_string(),
            ended_after: Some(17),
            unwritten_units: vec!["video v2".to_string()],
            unwritten_spanning_units: vec!["video v2".to_string()],
            ..Default::default()
        };
        let text = super::short_tape_lines(&only_spanning).join("\n");
        assert!(
            !text.contains("restorable only from another tape that holds it whole"),
            "{text}"
        );

        let disagrees = RebuildReport {
            label: "L6-0042".to_string(),
            volume_ended_after_mismatch: Some("12".to_string()),
            ..Default::default()
        };
        let text = super::short_tape_lines(&disagrees).join("\n");
        assert!(text.contains("an end after file 12"), "{text}");
        assert!(text.contains("it sealed full"), "{text}");
    }

    /// #478 (ADR-0012 items 121, 128 and 130): the rebuild names a range with
    /// its run on any ending (a span's tail seals full), each version it made
    /// current, and the to-do list's span half: the missing slices and the
    /// tapes the index names for them, or that it names none. Nothing is said
    /// for a tape with no spannable set.
    #[test]
    fn an_unreadable_seal_names_only_true_remedies_and_never_write_over_it() {
        let report = RebuildReport {
            label: "L6-0009".to_string(),
            volume_inserted: true,
            unsealed_reason: Some("no seal marker reads at file 40: Input/output error".into()),
            seal_read_failed: true,
            ..Default::default()
        };
        let text = super::unsealed_tape_lines(&report).join("\n");
        assert!(text.contains("COULD NOT BE READ"), "{text}");
        assert!(text.contains("QUARANTINED"), "{text}");
        assert!(text.contains("Do NOT run `volume write L6-0009`"), "{text}");
        assert!(text.contains("tapectl volume verify L6-0009"), "{text}");
        assert!(text.contains("RESTORE.sh"), "{text}");
        assert!(text.contains("cartridge erase"), "{text}");
        assert!(!text.contains("starts over from the beginning"), "{text}");
        assert!(!text.contains("write over the tape"), "{text}");
        // No seal at all (read, and absent) keeps its own words.
        let absent = RebuildReport {
            seal_read_failed: false,
            ..report
        };
        let text = super::unsealed_tape_lines(&absent).join("\n");
        assert!(text.contains("NO VALID SEAL MARKER"), "{text}");
    }

    #[test]
    fn a_range_and_a_span_in_progress_are_named_in_the_rebuild_report() {
        use crate::volume::rebuild::{RebuildReport, RebuiltRange, SpanHolder, SpanInProgress};
        let plain = RebuildReport {
            label: "L6-0003".to_string(),
            ..Default::default()
        };
        assert!(super::range_lines(&plain).is_empty());
        assert!(super::span_to_do_lines(&plain).is_empty());
        assert_eq!(super::range_units_json(&plain), serde_json::json!([]));
        assert_eq!(super::spans_in_progress_json(&plain), serde_json::json!([]));

        let holder = |label: &str, first, last| SpanHolder {
            label: label.to_string(),
            uuid: format!("uuid-{label}"),
            cartridge_serial: String::new(),
            state: "sealed".to_string(),
            first_slice: Some(first),
            last_slice: Some(last),
        };
        let tail = RebuildReport {
            label: "L6-0003".to_string(),
            range_units: vec![RebuiltRange {
                unit: "video".to_string(),
                version: 2,
                first_slice: 3,
                last_slice: 4,
                num_slices: 4,
            }],
            versions_promoted: vec!["photos v1".to_string()],
            spans_in_progress: vec![
                SpanInProgress {
                    unit: "video".to_string(),
                    version: 2,
                    num_slices: 4,
                    missing: vec![1, 2],
                    holders: vec![holder("L6-0001", 1, 2), holder("L6-0002", 1, 4)],
                },
                SpanInProgress {
                    unit: "music".to_string(),
                    version: 1,
                    num_slices: 9,
                    missing: vec![7, 8, 9],
                    holders: Vec::new(),
                },
            ],
            ..Default::default()
        };
        assert!(super::short_tape_lines(&tail).is_empty(), "a full seal");
        let text = super::range_lines(&tail).join("\n");
        assert!(text.contains("holds a RANGE"), "{text}");
        assert!(text.contains("video v2 (slices 3-4 of 4)"), "{text}");
        assert!(text.contains("not a copy on its own"), "{text}");
        assert!(text.contains("made current: photos v1"), "{text}");
        let todo = super::span_to_do_lines(&tail).join("\n");
        assert!(todo.contains("video v2: slices 1-2 of 4"), "{todo}");
        assert!(
            todo.contains("L6-0001 (slices 1-2); L6-0002 (slices 1-4)"),
            "{todo}"
        );
        assert!(
            todo.contains("tapectl catalog rebuild --from-volume --key <key>"),
            "{todo}"
        );
        assert!(todo.contains("music v1: slices 7-9 of 9"), "{todo}");
        assert!(todo.contains("names no tape holding them"), "{todo}");
        assert!(todo.contains("stays staged"), "{todo}");

        let json = super::range_units_json(&tail);
        assert_eq!(
            json,
            serde_json::json!([{
                "unit": "video", "version": 2, "first_slice": 3, "last_slice": 4,
                "num_slices": 4,
            }])
        );
        let spans = super::spans_in_progress_json(&tail);
        assert_eq!(spans[0]["missing_slices"], serde_json::json!([1, 2]));
        assert_eq!(spans[0]["holders"][1]["label"], "L6-0002");
        assert_eq!(spans[0]["holders"][1]["last_slice"], 4);
        assert_eq!(spans[1]["holders"], serde_json::json!([]));
    }

    /// Issue #458: a tape with no valid seal is said to be unsealed and not a
    /// copy, with what to do with the cartridge; a sealed one says nothing.
    /// The advice that applies to a lost write the catalog can adopt
    /// ("verify, then resume seals it") must not appear: no verify seals this.
    #[test]
    fn an_unsealed_tape_is_named_as_not_a_copy_and_never_offered_a_resume() {
        use crate::volume::rebuild::RebuildReport;
        let sealed = RebuildReport {
            label: "L6-0009".to_string(),
            ..Default::default()
        };
        assert!(super::unsealed_tape_lines(&sealed).is_empty());

        let inserted = RebuildReport {
            label: "L6-0009".to_string(),
            volume_inserted: true,
            unsealed_reason: Some("no seal marker reads at file 40".to_string()),
            ..Default::default()
        };
        let text = super::unsealed_tape_lines(&inserted).join("\n");
        assert!(text.contains("NO VALID SEAL MARKER"), "{text}");
        assert!(text.contains("no seal marker reads at file 40"), "{text}");
        assert!(text.contains("NOT a"), "{text}");
        assert!(text.contains("copy"), "{text}");
        assert!(text.contains("tapectl volume retire L6-0009"), "{text}");
        assert!(text.contains("tapectl cartridge erase"), "{text}");
        assert!(
            !text.contains("volume resume"),
            "no verify seals it: {text}"
        );

        let over_sealed = RebuildReport {
            found_volume_status: Some("sealed".to_string()),
            ..inserted.clone()
        };
        let text = super::unsealed_tape_lines(&over_sealed).join("\n");
        assert!(text.contains("already holds"), "{text}");
        assert!(text.contains("\"sealed\""), "{text}");
        assert!(text.contains("left that row alone"), "{text}");
    }

    /// DI-6 (#613): a tape whose seal marker reads but does not seal it (it
    /// binds another front index, or names another volume) is one `volume
    /// write` refuses (ADR-0003). The advice names what works: retire, then
    /// `cartridge erase`; never "write over it", never "starts over".
    #[test]
    fn a_seal_that_refuses_a_write_is_never_advised_to_be_written_over() {
        use crate::volume::rebuild::RebuildReport;
        let base = RebuildReport {
            label: "L6-0009".to_string(),
            volume_inserted: true,
            unsealed_reason: Some(
                "the seal marker binds a front index hashing to 00, but the front index (file 3) \
                 on this tape hashes to ab"
                    .to_string(),
            ),
            seal_refuses_write: true,
            ..Default::default()
        };
        for found in [None, Some("initialized"), Some("sealed")] {
            let report = RebuildReport {
                found_volume_status: found.map(str::to_string),
                volume_inserted: found.is_none(),
                ..base.clone()
            };
            let text = super::unsealed_tape_lines(&report).join("\n");
            assert!(!text.contains("starts over"), "{found:?}: {text}");
            assert!(!text.contains("write over the tape"), "{found:?}: {text}");
            assert!(
                text.contains("`tapectl volume write L6-0009` refuses"),
                "{found:?}: {text}"
            );
            assert!(text.contains("ADR-0003"), "{found:?}: {text}");
            assert!(
                text.contains("tapectl volume retire L6-0009"),
                "{found:?}: {text}"
            );
            assert!(
                text.contains("tapectl cartridge erase"),
                "{found:?}: {text}"
            );
            assert!(text.contains("RESTORE.sh"), "{found:?}: {text}");
        }
        // The control: with no seal that parses, the advice is as it was.
        let absent = RebuildReport {
            seal_refuses_write: false,
            ..base
        };
        let text = super::unsealed_tape_lines(&absent).join("\n");
        assert!(text.contains("starts over from the beginning"), "{text}");
    }

    /// DI-7 (#613): a seal found where the front index plans it, after File
    /// 0's pointer found none, is said, naming both positions.
    #[test]
    fn a_seal_found_by_the_front_index_plan_is_said() {
        use crate::volume::rebuild::RebuildReport;
        let plain = RebuildReport {
            label: "L6-0009".to_string(),
            ..Default::default()
        };
        assert!(super::seal_pointer_lines(&plain).is_empty());
        let found = RebuildReport {
            seal_found_by_front_index: Some((12, 52)),
            ..plain
        };
        let text = super::seal_pointer_lines(&found).join("\n");
        assert!(text.contains("file 12"), "{text}");
        assert!(text.contains("file 52"), "{text}");
        assert!(text.contains("File 0"), "{text}");
        assert!(text.contains("front index"), "{text}");
    }

    /// Issue #305: the tape's dates are printed, and an absent one is named
    /// as unknown rather than dropped.
    #[test]
    fn the_tape_dates_line_names_each_date_or_says_it_is_unknown() {
        assert_eq!(
            super::tape_dates_line(
                Some("2026-09-11 00:00:00"),
                Some("2026-09-12 03:04:05"),
                Some(7)
            ),
            "on tape: written 2026-09-11 00:00:00 UTC, sealed 2026-09-12 03:04:05 UTC, \
             chip load count at write 7"
        );
        let none = super::tape_dates_line(None, None, None);
        assert!(none.contains("File 0 has no created_at"), "{none}");
        assert!(none.contains("no valid seal marker"), "{none}");
        assert!(none.ends_with("chip load count at write unknown"), "{none}");
    }

    // --- issue #110 item 1: short-hash elision must not panic ---

    #[test]
    fn short_hash_elides_a_full_length_hash() {
        let h = "0123456789abcdef0123456789abcdef";
        assert_eq!(super::short_hash(h), "0123456789ab...");
    }

    /// The actual defect: `&s[..12]` panicked here. A read-only listing must
    /// survive a truncated or hand-edited row.
    #[test]
    fn short_hash_returns_a_short_string_whole_instead_of_panicking() {
        assert_eq!(super::short_hash("abc"), "abc");
        assert_eq!(super::short_hash(""), "");
    }

    /// Exactly 12 is the boundary `..12` gets right and off-by-one gets wrong.
    #[test]
    fn short_hash_handles_the_exact_boundary() {
        assert_eq!(super::short_hash("0123456789ab"), "0123456789ab...");
    }

    /// Byte-slicing also panics mid-UTF-8. Hashes are hex, but the function
    /// is a general string helper and must not be a landmine for a future
    /// caller.
    #[test]
    fn short_hash_does_not_panic_on_multibyte_characters() {
        let s = "ααααααα"; // 7 chars, 14 bytes — byte 12 is mid-character
        let out = super::short_hash(s);
        assert!(!out.is_empty());
    }

    use super::*;
    use crate::db;

    // --- Issue #236 finding 1: `escrow_unknown_lines` must print the cause
    // actually observed, not assert the Gap sentence for every arm. ---

    #[test]
    fn escrow_unknown_lines_names_the_gap_for_a_confirmed_non_recipient() {
        let report = RebuildReport {
            key_is_escrow: true,
            escrow_attest_not_recipient: 2,
            unknown_remaining: 2,
            ..Default::default()
        };
        let lines = escrow_unknown_lines(&report, true);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("is not a recipient"),
            "the confirmed-Gap arm must say so: {lines:?}"
        );
        assert!(
            lines[0].contains("permanent"),
            "a confirmed non-recipient never changes on re-run: {lines:?}"
        );
    }

    /// The defect this fix is about: an unreadable slice header is an I/O
    /// failure, not proof the escrow key is not a recipient. Pre-#236 this
    /// printed the SAME "not a recipient" sentence `escrow_attest_not_recipient`
    /// gets above -- collapsing Unknown into Gap.
    #[test]
    fn escrow_unknown_lines_never_asserts_gap_for_an_unreadable_header() {
        let report = RebuildReport {
            key_is_escrow: true,
            escrow_attest_unreadable: 1,
            unknown_remaining: 1,
            label: "L6-0004".to_string(),
            ..Default::default()
        };
        let lines = escrow_unknown_lines(&report, true);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            !lines[0].contains("is not a recipient"),
            "an unreadable header must never assert the confirmed Gap sentence: {lines:?}"
        );
        assert!(
            lines[0].contains("could not be read"),
            "the unreadable arm must say so: {lines:?}"
        );
        assert!(
            lines[0].contains("volume verify L6-0004"),
            "the remedy must name the actual volume: {lines:?}"
        );
    }

    /// Same shape, the other arm: a header that could not PARSE is also not
    /// proof of non-recipiency.
    #[test]
    fn escrow_unknown_lines_never_asserts_gap_for_an_unparseable_header() {
        let report = RebuildReport {
            key_is_escrow: true,
            escrow_attest_unparseable: 1,
            unknown_remaining: 1,
            ..Default::default()
        };
        let lines = escrow_unknown_lines(&report, true);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            !lines[0].contains("is not a recipient"),
            "an unparseable header must never assert the confirmed Gap sentence: {lines:?}"
        );
        assert!(lines[0].contains("did not parse"), "{lines:?}");
    }

    /// All three arms can occur in one run (a damaged patch of tape plus a
    /// genuinely uncovered unit) -- each must get its own line.
    #[test]
    fn escrow_unknown_lines_reports_every_observed_cause_separately() {
        let report = RebuildReport {
            key_is_escrow: true,
            escrow_attest_not_recipient: 1,
            escrow_attest_unreadable: 1,
            escrow_attest_unparseable: 1,
            unknown_remaining: 3,
            label: "L6-0004".to_string(),
            ..Default::default()
        };
        let lines = escrow_unknown_lines(&report, true);
        assert_eq!(lines.len(), 3, "{lines:?}");
    }

    /// The sub-finding: the no-escrow-attempted remedies must name
    /// `--from-volume`, the flag `catalog rebuild` hard-refuses without.
    #[test]
    fn escrow_unknown_lines_remedy_names_from_volume() {
        let report = RebuildReport {
            key_is_escrow: false,
            unknown_remaining: 1,
            ..Default::default()
        };
        for registered in [true, false] {
            let lines = escrow_unknown_lines(&report, registered);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("catalog rebuild --from-volume"),
                "the remedy must name --from-volume (registered={registered}): {lines:?}"
            );
        }
    }

    // --- Issue #236 finding 3: the supersession note must name only
    // things that run in the state that prints it. ---

    #[test]
    fn cartridge_supersession_note_never_names_a_nonexistent_flag() {
        let note = cartridge_supersession_note("OLD-BARCODE", "NEW-BARCODE");
        assert!(
            !note.contains("--cartridge"),
            "`catalog rebuild` has no --cartridge flag: {note}"
        );
        assert!(note.contains("OLD-BARCODE"), "{note}");
        assert!(note.contains("NEW-BARCODE"), "{note}");
        assert!(note.contains("File 0"), "{note}");
        assert!(note.contains("ADR-0012"), "{note}");
    }

    /// ADR-0012 item 226: the note names the label another cartridge wears,
    /// the placeholder this one keeps, and the command that changes it.
    #[test]
    fn label_taken_note_names_the_label_the_placeholder_and_relabel() {
        let note = label_taken_note("L6-0001", "HU1234ABCD");
        assert!(note.contains("\"L6-0001\""), "{note}");
        assert!(note.contains("\"HU1234ABCD\""), "{note}");
        assert!(
            note.contains("`tapectl cartridge relabel HU1234ABCD <barcode>`"),
            "{note}"
        );
        assert!(!note.contains("--cartridge"), "{note}");
    }

    // --- C2 pins: `catalog list`/`catalog locate` --json shapes, locked down
    // BEFORE the row structs are retyped (issue: C2 row-listing drift). ---

    /// Issue #236 finding 5: `path` used to store `"d "`/`"  "` prefixed
    /// onto the real path for table display, with `.trim()` clearing it for
    /// JSON -- which strips whitespace only, so a directory row's `"d "`
    /// prefix SURVIVED into JSON (`"path": "d subdir"`, matching nothing on
    /// tape or disk and indistinguishable from a genuine file literally
    /// named that). This pin was updated to keep asserting that broken
    /// value, which was itself part of the defect (a test asserting
    /// yesterday's wrong output is not "pinned", it is stale). `path` now
    /// holds the real path unconditionally and `is_directory` is the
    /// additive fact a `--json` consumer needs to tell the two apart; the
    /// `"d "` prefix survives ONLY in the table, via `Self::display_path`.
    #[test]
    /// This pins the JSON SHAPE — key names, key ordering, null handling —
    /// and nothing else. It feeds `size` AND `size_bytes` in as literals, so
    /// the humaniser is never called and this test cannot catch a unit
    /// change; the formatter itself is pinned in `crate::util`. The literal
    /// moved `KB` -> `KiB` with issue #204 only so the fixture stops
    /// modelling output the code no longer produces. Do not add a unit
    /// assertion here: put it on the formatter, where it can actually fail.
    /// `size_bytes` (issue #205) is additive: `None` for the directory row,
    /// `Some(n)` for the file row -- what production actually maps is
    /// proven separately below, by calling `file_row` directly, since a
    /// literal here proves only that the struct serialises, not that the
    /// mapping into it is correct (the exact gap #205 found).
    fn pin_file_rows_json_shape() {
        let rows = vec![
            FileRow {
                path: "subdir".to_string(),
                size: "-".to_string(),
                size_bytes: None,
                modified: Some("2026-01-01T00:00:00Z".to_string()),
                sha256: "(unstaged)".to_string(),
                is_directory: true,
            },
            FileRow {
                path: "some/file.txt".to_string(),
                size: "1.2 KiB".to_string(),
                size_bytes: Some(1229),
                modified: None,
                sha256: "0123456789ab...".to_string(),
                is_directory: false,
            },
        ];
        let value = file_rows_to_json(&rows);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"is_directory":true,"modified":"2026-01-01T00:00:00Z","path":"subdir","sha256":"(unstaged)","size":"-","size_bytes":null},{"is_directory":false,"modified":null,"path":"some/file.txt","sha256":"0123456789ab...","size":"1.2 KiB","size_bytes":1229}]"#
        );
    }

    /// Issue #205: `size_bytes` must carry the exact byte count even when
    /// the humaniser's one-decimal rounding makes two different sizes
    /// render identically -- 1_234_567 and 1_240_000 both round to
    /// `"1.2 MiB"`. Calling `file_row` directly (the real production
    /// mapping, not a literal restated into the struct) is the point: the
    /// existing pin above never calls it and so never called the humaniser
    /// either, which is exactly how a rounding regression got through
    /// unnoticed.
    #[test]
    fn size_bytes_survives_the_humanisers_rounding_collision() {
        let a = file_row("a".to_string(), 1_234_567, false, None, None);
        let b = file_row("b".to_string(), 1_240_000, false, None, None);
        assert_eq!(
            a.size, b.size,
            "both sizes should round to the same display string"
        );
        assert_eq!(a.size_bytes, Some(1_234_567));
        assert_eq!(b.size_bytes, Some(1_240_000));
        assert_ne!(a.size_bytes, b.size_bytes);
    }

    /// A directory row's `size_bytes` is `None`, not `Some(0)`. The `files`
    /// table's `size_bytes` column literally stores `0` for a directory
    /// (`staging/mod.rs`'s manifest walk), which is a placeholder for "not
    /// measured", not a real content size -- `Some(0)` would make a
    /// directory indistinguishable from a genuine empty file to a machine
    /// JSON consumer.
    #[test]
    fn directory_row_has_no_size_bytes() {
        let row = file_row("subdir".to_string(), 0, true, None, None);
        assert_eq!(row.size, "-");
        assert_eq!(row.size_bytes, None);
    }

    /// Issue #236 finding 5: `path` must hold the REAL path unconditionally
    /// -- the `"d "` table marker used to be baked into `path` itself by
    /// `file_row`, so a directory's JSON `path` came out `"d subdir"`,
    /// matching nothing on tape or disk and indistinguishable from a
    /// genuine file literally named that. `is_directory` is the additive
    /// fact a `--json` consumer needs; the marker survives ONLY in
    /// `Self::display_path`, the table-only rendering.
    #[test]
    fn file_row_path_carries_no_table_prefix_is_directory_is_additive() {
        let dir = file_row("subdir".to_string(), 0, true, None, None);
        assert_eq!(dir.path, "subdir", "the real path, not \"d subdir\"");
        assert!(dir.is_directory);
        assert_eq!(dir.display_path(), "d subdir", "the prefix is table-only");

        let file = file_row("some/file.txt".to_string(), 10, false, None, None);
        assert_eq!(file.path, "some/file.txt");
        assert!(!file.is_directory);
        assert_eq!(file.display_path(), "  some/file.txt");
    }

    /// Pins the WHOLE `--json` shape, including `last_verified` (issue
    /// #196) and `condition` (issue #242). Every key present before this
    /// change keeps its exact prior value and position (`serde_json::
    /// Value`'s map is a `BTreeMap`, so keys sort alphabetically) --
    /// `condition` is additive alongside them, per the C2b discipline. One
    /// row is aged, the other `null` (never verified), and one row's
    /// condition is quarantined while its status still reads "sealed" (the
    /// exact shape the amendment is about), so the pin also proves the two
    /// render as different JSON values, not just different table text.
    #[test]
    fn pin_location_rows_json_shape() {
        let rows = vec![
            LocationRow {
                volume: "L6-0001".to_string(),
                status: "sealed".to_string(),
                condition: "ok".to_string(),
                location: "unknown".to_string(),
                version: 1,
                slices: 3,
                holds: "whole".to_string(),
                written: "2026-07-01T00:00:00Z".to_string(),
                serviceable: true,
                warehouse: vec![],
                escrow: "-".to_string(),
                last_verified: Some("2026-06-01 00:00:00".to_string()),
            },
            LocationRow {
                volume: "L6-0002".to_string(),
                status: "sealed".to_string(),
                condition: "quarantined".to_string(),
                location: "parents-house".to_string(),
                version: 2,
                slices: 0,
                holds: "slices 1-2".to_string(),
                written: String::new(),
                serviceable: false,
                warehouse: vec!["glacier".to_string(), "vault2".to_string()],
                escrow: "?".to_string(),
                last_verified: None,
            },
        ];
        let value = location_rows_to_json(&rows);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"[{"condition":"ok","escrow":"-","holds":"whole","last_verified":"2026-06-01T00:00:00Z","location":"unknown","serviceable":true,"slices":3,"status":"sealed","version":1,"volume":"L6-0001","warehouse_deposits":[],"written":"2026-07-01T00:00:00Z"},{"condition":"quarantined","escrow":"?","holds":"slices 1-2","last_verified":null,"location":"parents-house","serviceable":false,"slices":0,"status":"sealed","version":2,"volume":"L6-0002","warehouse_deposits":["glacier","vault2"],"written":""}]"#
        );
    }

    /// Rule #6's discipline made concrete: every key that existed BEFORE
    /// this change is still present with its old meaning, and the new key
    /// is additive alongside them -- not a replacement for any of them.
    #[test]
    fn json_gains_last_verified_additively_without_disturbing_existing_keys() {
        let rows = vec![LocationRow {
            volume: "L6-0001".to_string(),
            status: "sealed".to_string(),
            condition: "ok".to_string(),
            location: "unknown".to_string(),
            version: 1,
            slices: 3,
            holds: "whole".to_string(),
            written: "2026-07-01T00:00:00Z".to_string(),
            serviceable: true,
            warehouse: vec![],
            escrow: "-".to_string(),
            last_verified: Some("2026-06-01 00:00:00".to_string()),
        }];
        let value = location_rows_to_json(&rows);
        let obj = value[0].as_object().unwrap();
        assert_eq!(obj.get("volume").unwrap(), "L6-0001");
        assert_eq!(obj.get("status").unwrap(), "sealed");
        assert_eq!(obj.get("location").unwrap(), "unknown");
        assert_eq!(obj.get("version").unwrap(), 1);
        assert_eq!(obj.get("slices").unwrap(), 3);
        assert_eq!(obj.get("written").unwrap(), "2026-07-01T00:00:00Z");
        assert_eq!(obj.get("serviceable").unwrap(), true);
        assert!(obj
            .get("warehouse_deposits")
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(obj.get("escrow").unwrap(), "-");
        // The new keys (issue #196's last_verified, issue #242's condition).
        // Review 15 UX2-2 (item 212): a time in JSON is RFC 3339 with `Z`.
        assert_eq!(obj.get("last_verified").unwrap(), "2026-06-01T00:00:00Z");
        assert_eq!(obj.get("condition").unwrap(), "ok");
    }

    /// #478 (ADR-0012 items 121 and 127): `locate` lists a range holder
    /// beside a whole copy, saying what each holds: `whole` for the
    /// completed write, the run of written slices for the range. A `cut`
    /// write holds nothing and is not listed.
    #[test]
    fn locate_lists_a_range_holder_with_its_run() {
        let conn = setup_unit_on_two_volumes("span", "sealed");
        let unit_id = unit_id_of(&conn, "span");
        let (set, snap): (i64, i64) = conn
            .query_row("SELECT id, snapshot_id FROM stage_sets", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        for n in 1..=3 {
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (?1, ?2, 1, 1, 'p', ?3)",
                params![set, n, format!("e{n}")],
            )
            .unwrap();
        }
        for (label, status) in [("L6-RANGE", "range")] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            let volume = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status,
                                     completed_at)
                 VALUES (?1, ?2, ?3, ?4, '2026-10-21T00:00:00Z')",
                params![set, snap, volume, status],
            )
            .unwrap();
            let write = conn.last_insert_rowid();
            // Slices 1 and 2 written, slice 3 planned past the end.
            for (n, position, wp_status) in
                [(1, 10, "written"), (2, 11, "written"), (3, 12, "pending")]
            {
                conn.execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                     SELECT ?1, id, ?3, ?4 FROM stage_slices
                      WHERE stage_set_id = ?2 AND slice_number = ?5",
                    params![write, set, position.to_string(), wp_status, n],
                )
                .unwrap();
            }
        }
        let rows = locate_rows(&conn, unit_id).unwrap();
        let holds: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.volume.as_str(), r.holds.as_str()))
            .collect();
        assert_eq!(
            holds,
            [
                ("L6-OTHER", "whole"),
                ("L6-RANGE", "slices 1-2"),
                ("L6-SEALED", "whole")
            ]
        );
        let json = location_rows_to_json(&rows);
        assert_eq!(json[1]["holds"], "slices 1-2");
    }

    /// A unit with completed writes to two volumes: one `sealed`, one in
    /// `second_status`. The second volume is given a physical location; the
    /// first deliberately is not, so the `unknown` fallback is exercised too.
    fn setup_unit_on_two_volumes(name: &str, second_status: &str) -> Connection {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            params![format!("uuid-{name}"), name, tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/src')",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
             VALUES (?1, 'staged', 524288, 3)",
            params![snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO locations (name, description) VALUES ('parents-house', 'offsite')",
            [],
        )
        .unwrap();
        let loc_id = conn.last_insert_rowid();

        // Volume 1: sealed, NO location recorded.
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES ('L6-SEALED', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let v1 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
             VALUES (?1, ?2, ?3, 'completed', '2026-07-01T00:00:00Z')",
            params![ss_id, snap_id, v1],
        )
        .unwrap();

        // Volume 2: the status/condition under test, WITH a location
        // recorded. Issue #242: 'quarantined' is a condition now, not a
        // status -- translate it onto `observed_condition`, leaving
        // `status` at 'sealed'.
        let (status_value, condition_value) = if second_status == "quarantined" {
            ("sealed", "quarantined")
        } else {
            (second_status, "ok")
        };
        conn.execute(
            &format!(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status, observed_condition, location_id)
                 VALUES ('L6-OTHER', 'lto', 'lto0', 'LTO-6', 2500000000000, '{status_value}', '{condition_value}', {loc_id})"
            ),
            [],
        )
        .unwrap();
        let v2 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status, completed_at)
             VALUES (?1, ?2, ?3, 'completed', '2026-07-02T00:00:00Z')",
            params![ss_id, snap_id, v2],
        )
        .unwrap();

        conn
    }

    fn unit_id_of(conn: &Connection, name: &str) -> i64 {
        conn.query_row("SELECT id FROM units WHERE name = ?1", params![name], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn assert_second_volume_is_not_serviceable(status: &str) {
        let name = format!("loc-{status}");
        let conn = setup_unit_on_two_volumes(&name, status);
        let rows = locate_rows(&conn, unit_id_of(&conn, &name)).unwrap();

        // Both volumes are still LISTED — locate must not hide a cartridge
        // that physically holds the data; it must label it honestly.
        assert_eq!(rows.len(), 2, "both volumes must be listed, got {rows:?}");

        let other = rows
            .iter()
            .find(|r| r.volume == "L6-OTHER")
            .expect("the non-sealed volume must still appear");
        // Issue #242: 'quarantined' shows up in the CONDITION column now,
        // with `status` reading 'sealed' underneath it -- the status column
        // alone must show the real state for every OTHER status, unchanged.
        if status == "quarantined" {
            assert_eq!(
                other.status, "sealed",
                "status column must show the real state"
            );
            assert_eq!(
                other.condition, "quarantined",
                "condition column must show the real state"
            );
        } else {
            assert_eq!(
                other.status, status,
                "status column must show the real state"
            );
            assert_eq!(other.condition, "ok");
        }
        assert!(
            !other.serviceable,
            "a {status} volume cannot serve a restore (ADR-0004)"
        );

        let sealed = rows
            .iter()
            .find(|r| r.volume == "L6-SEALED")
            .expect("the sealed volume must appear");
        assert!(sealed.serviceable);
    }

    #[test]
    fn locate_marks_a_quarantined_volume_unserviceable() {
        assert_second_volume_is_not_serviceable("quarantined");
    }

    #[test]
    fn locate_marks_a_retired_volume_unserviceable() {
        assert_second_volume_is_not_serviceable("retired");
    }

    #[test]
    fn locate_marks_an_erased_volume_unserviceable() {
        assert_second_volume_is_not_serviceable("erased");
    }

    #[test]
    fn locate_reports_physical_location_and_falls_back_to_unknown() {
        // The whole point of "locate" is telling an operator where to go.
        // A volume with no recorded location must still be listed, as
        // `unknown` — not silently dropped by an inner join.
        let conn = setup_unit_on_two_volumes("loc-place", "sealed");
        let rows = locate_rows(&conn, unit_id_of(&conn, "loc-place")).unwrap();

        let placed = rows.iter().find(|r| r.volume == "L6-OTHER").unwrap();
        assert_eq!(placed.location, "parents-house");

        let unplaced = rows.iter().find(|r| r.volume == "L6-SEALED").unwrap();
        assert_eq!(
            unplaced.location, "unknown",
            "a volume with NULL location_id must appear as unknown, not vanish"
        );
    }

    /// Issue #196: `locate_rows`'s MERGE of `per_volume_verification` into
    /// each row, not just the query in isolation. A wrong key or a
    /// silently-defaulted lookup would make every row read `never` and
    /// every other test here would still pass -- the JSON pins build
    /// `LocationRow` literals directly, and `policy::evidence`'s own tests
    /// never touch `catalog::locate_rows` at all. This is the one place
    /// that exercises the actual merge, end to end.
    ///
    /// Also pins the `outcome = 'passed'` filter at this layer: L6-SEALED
    /// gets a `'failed'` session and must still render as never-verified,
    /// not pick up the failed attempt's timestamp.
    #[test]
    fn locate_rows_carries_last_verified_from_the_evidence_module_per_volume() {
        let conn = setup_unit_on_two_volumes("loc-verified", "sealed");
        let other_id: i64 = conn
            .query_row("SELECT id FROM volumes WHERE label = 'L6-OTHER'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let sealed_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = 'L6-SEALED'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // A full readback is dated by its start (ADR-0012 2026-10-07 item
        // 30); this one started and completed in the same second.
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, started_at, completed_at, outcome)
             VALUES (?1, '2026-08-01 12:00:00', '2026-08-01 12:00:00', 'passed')",
            params![other_id],
        )
        .unwrap();
        // A FAILED session on the other volume must not count as evidence
        // -- `outcome = 'passed'` lives in the join's ON clause precisely
        // so this row still renders `None`, not the failed attempt's date.
        conn.execute(
            "INSERT INTO verification_sessions (volume_id, completed_at, outcome)
             VALUES (?1, '2026-08-15 00:00:00', 'failed')",
            params![sealed_id],
        )
        .unwrap();

        let rows = locate_rows(&conn, unit_id_of(&conn, "loc-verified")).unwrap();
        assert_eq!(rows.len(), 2);

        let verified = rows.iter().find(|r| r.volume == "L6-OTHER").unwrap();
        assert_eq!(
            verified.last_verified.as_deref(),
            Some("2026-08-01 12:00:00"),
            "L6-OTHER's passed session must surface as its last_verified"
        );

        let never = rows.iter().find(|r| r.volume == "L6-SEALED").unwrap();
        assert_eq!(
            never.last_verified, None,
            "L6-SEALED has only a FAILED session -- it must still render as \
             never-verified, not pick up the failed attempt's timestamp: {never:?}"
        );
    }

    /// Issue #73 / ADR-0006: `locate` answers "where do I go to get this
    /// back". For a deposited volume one of the answers is a warehouse,
    /// and it must be visible as its own column -- never folded into
    /// `Location`, which means where the CARTRIDGE physically sits.
    #[test]
    fn locate_shows_a_volumes_warehouse_deposits() {
        let (conn, unit_id, vol) =
            crate::policy::coverage::tests::setup_unit_with_deposit("active");
        let rows = locate_rows(&conn, unit_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].location, "home",
            "the cartridge is still on a shelf"
        );
        assert_eq!(rows[0].warehouse, vec!["glacier".to_string()]);

        conn.execute(
            "DELETE FROM volume_deposits WHERE volume_id = ?1",
            params![vol],
        )
        .unwrap();
        let rows = locate_rows(&conn, unit_id).unwrap();
        assert!(
            rows[0].warehouse.is_empty(),
            "no deposits renders as an empty list"
        );
    }

    #[test]
    fn locate_agrees_with_the_copy_derivation_about_eligibility() {
        // The property that matters: `locate`'s serviceable flag and the
        // copy-count derivation the destructive gates consume must never
        // disagree about the same volume. Both route through
        // `policy::coverage::eligible` (issue #89) — this pins it.
        let conn = setup_unit_on_two_volumes("loc-agree", "quarantined");
        let unit_id = unit_id_of(&conn, "loc-agree");
        let rows = locate_rows(&conn, unit_id).unwrap();

        let serviceable_count = rows.iter().filter(|r| r.serviceable).count() as i64;

        // Routed through the gates' own expression rather than a seventh
        // hand-written copy of it (issue #73). Note the scope of the
        // claim: `serviceable` counts TAPE rows, while the gate count also
        // includes warehouse deposits (ADR-0006), so these are equal for
        // an ALL-TAPE unit -- which this fixture is, deliberately. Add a
        // deposit here and the two must diverge; that is correct, not a
        // regression.
        let gate_count: i64 = conn
            .query_row(
                &format!(
                    "SELECT {}",
                    crate::policy::coverage::copy_count_expr(
                        &crate::policy::coverage::CoverageQuery {
                            scope: crate::policy::coverage::CoverageScope::Unit {
                                id_expr: "?1",
                                current_only: false,
                            },
                            exclude_volume: None,
                        }
                    )
                ),
                params![unit_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM volume_deposits", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "this equality only holds for an all-tape unit"
        );

        assert_eq!(
            serviceable_count, gate_count,
            "locate's serviceable count must equal the gates' copy count"
        );
        assert_eq!(gate_count, 1, "only the sealed volume counts");
    }

    // --- issue #235: `catalog rebuild --json` carries the zero-copy
    // evidence, not just the displaced label ---

    use crate::volume::rebuild;

    fn report_with_displacement(units: Vec<(&str, &str, i64)>) -> rebuild::RebuildReport {
        rebuild::RebuildReport {
            displaced: vec![rebuild::DisplacedVolume {
                label: "L6-STALE".to_string(),
                units: units
                    .into_iter()
                    .map(|(name, status, other_copies)| rebuild::DisplacedUnit {
                        unit_name: name.to_string(),
                        unit_status: status.to_string(),
                        other_copies,
                    })
                    .collect(),
                warning: vec!["warning: ...".to_string()],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn rebuild_json_names_the_unit_a_displacement_takes_to_zero_copies() {
        let report = report_with_displacement(vec![
            ("archive", "tape_only", 1),
            ("photos", "tape_only", 0),
        ]);
        let json = displacements_json(&report);
        assert_eq!(
            json,
            serde_json::json!([{
                "label": "L6-STALE",
                "units": [
                    {"unit": "archive", "status": "tape_only", "other_copies": 1},
                    {"unit": "photos", "status": "tape_only", "other_copies": 0},
                ],
                "zero_copy_units": ["photos"],
            }])
        );
    }

    /// The discrimination: a displaced volume whose units all keep coverage
    /// elsewhere reports an EMPTY `zero_copy_units`, not every unit on it.
    #[test]
    fn rebuild_json_leaves_zero_copy_units_empty_when_nothing_went_to_zero() {
        let report =
            report_with_displacement(vec![("archive", "tape_only", 1), ("photos", "active", 2)]);
        let json = displacements_json(&report);
        assert_eq!(json[0]["zero_copy_units"], serde_json::json!([]));
        assert_eq!(json[0]["units"].as_array().unwrap().len(), 2);
    }

    // ── issue #380: search the newest version; stats from per-version totals ──

    /// One seeded file: `(path, size, file_type)`.
    type SeedFile<'a> = (&'a str, i64, &'a str);
    /// One seeded version: `(version, status, file_count, total_size, files)`.
    type SeedVersion<'a> = (i64, &'a str, i64, i64, &'a [SeedFile<'a>]);

    /// A unit `name` whose versions are `versions`.
    fn seed_versions(conn: &Connection, name: &str, versions: &[SeedVersion<'_>]) {
        conn.execute(
            "INSERT OR IGNORE INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid: i64 = conn
            .query_row("SELECT id FROM tenants WHERE name = 't'", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES (?1, ?2, ?3, 'mtime_size', 1, 'active')",
            params![format!("uuid-{name}"), name, tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        for (version, status, file_count, total_size, files) in versions {
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, ?2, ?3, '/src', ?4, ?5)",
                params![unit_id, version, status, file_count, total_size],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            for (path, size, file_type) in *files {
                db::files::fixture::insert(conn, snap_id, path, *size, file_type, None);
            }
        }
    }

    const REPORT_V1: &[SeedFile<'static>] = &[
        ("docs", 0, "dir"),
        ("docs/report.txt", 10, "regular"),
        ("old/gone.txt", 5, "regular"),
    ];
    const REPORT_V2: &[SeedFile<'static>] =
        &[("docs", 0, "dir"), ("docs/report.txt", 10, "regular")];

    /// ADR-0012 item 297 (#569): a query typed as bytes finds a name that is
    /// not UTF-8, and one with a backslash, which the catalog keeps escaped;
    /// the hit shows the escaped form.
    #[test]
    fn search_takes_the_typed_query_as_bytes_and_escapes_it() {
        use std::os::unix::ffi::OsStrExt;
        let conn = db::open_memory().unwrap();
        seed_versions(
            &conn,
            "u",
            &[(
                1,
                "current",
                3,
                30,
                &[
                    ("docs", 0, "dir"),
                    ("docs/caf\\xe9 menu.txt", 10, "regular"),
                    ("docs/back\\\\slash notes.txt", 10, "regular"),
                    ("docs/plain.txt", 10, "regular"),
                ],
            )],
        );
        let found = |typed: &[u8]| -> Vec<String> {
            search_typed(&conn, std::ffi::OsStr::from_bytes(typed), 50, false)
                .unwrap()
                .into_iter()
                .map(|h| h.path)
                .collect()
        };
        assert_eq!(found(b"caf\xe9 menu"), ["docs/caf\\xe9 menu.txt"]);
        assert_eq!(
            found(b"back\\slash notes"),
            ["docs/back\\\\slash notes.txt"]
        );
        assert_eq!(found(b"plain"), ["docs/plain.txt"]);
    }

    /// The acceptance test of #380: a file unchanged across two versions is
    /// ONE hit by default, from the newest version. It used to be one hit per
    /// version, ranked by bm25 over every match.
    #[test]
    fn search_lists_a_file_once_from_the_newest_version_by_default() {
        let conn = db::open_memory().unwrap();
        seed_versions(
            &conn,
            "u",
            &[
                (1, "current", 2, 15, REPORT_V1),
                (2, "current", 1, 10, REPORT_V2),
            ],
        );

        let hits = search_rows(&conn, "report", 50, false).unwrap();
        assert_eq!(
            hits,
            vec![SearchHit {
                path: "docs/report.txt".into(),
                size: 10,
                unit: "u".into(),
                version: 2,
            }],
            "one hit, from the newest version"
        );
        assert!(
            search_rows(&conn, "gone", 50, false).unwrap().is_empty(),
            "a file only an older version holds is not in the newest version"
        );
    }

    #[test]
    fn search_all_versions_lists_a_file_once_per_version_in_path_order() {
        let conn = db::open_memory().unwrap();
        seed_versions(
            &conn,
            "u",
            &[
                (1, "current", 2, 15, REPORT_V1),
                (2, "current", 1, 10, REPORT_V2),
            ],
        );
        seed_versions(
            &conn,
            "a-unit",
            &[(1, "current", 1, 3, &[("report/zz.txt", 3, "regular")])],
        );

        let hits: Vec<(String, String, i64)> = search_rows(&conn, "report", 50, true)
            .unwrap()
            .into_iter()
            .map(|h| (h.unit, h.path, h.version))
            .collect();
        assert_eq!(
            hits,
            vec![
                ("a-unit".into(), "report/zz.txt".into(), 1),
                ("u".into(), "docs/report.txt".into(), 1),
                ("u".into(), "docs/report.txt".into(), 2),
            ],
            "every version, ordered by unit, path and version; directories never"
        );
        assert_eq!(search_rows(&conn, "report", 2, true).unwrap().len(), 2);
        assert!(search_rows(&conn, "  //  ", 50, true).unwrap().is_empty());
    }

    /// Review 15 #24 (UX1-4): a search cut at `--limit` says so, and one
    /// that is not keeps its count.
    #[test]
    fn a_search_cut_at_its_limit_says_first_n_shown() {
        let conn = db::open_memory().unwrap();
        seed_versions(
            &conn,
            "u",
            &[
                (1, "current", 2, 15, REPORT_V1),
                (2, "current", 1, 10, REPORT_V2),
            ],
        );
        seed_versions(
            &conn,
            "a-unit",
            &[(1, "current", 1, 3, &[("report/zz.txt", 3, "regular")])],
        );
        let typed = std::ffi::OsStr::new("report");
        let (rows, cut) = search_page(&conn, typed, 2, true).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(cut, "three hits matched and two were shown");
        assert_eq!(
            search_count_line(rows.len(), cut),
            "first 2 shown; --limit for more"
        );
        // Positive control: the whole answer fits, so it is a count.
        let (rows, cut) = search_page(&conn, typed, 3, true).unwrap();
        assert_eq!((rows.len(), cut), (3, false));
        assert_eq!(search_count_line(rows.len(), cut), "3 results");
    }

    /// `catalog stats` sums each version's own totals instead of scanning
    /// every file row: `files` counts non-directory entries and `total_size`
    /// regular-file bytes, and a purged version (no file list) counts for
    /// nothing. The scan counted the directory and the symlink's target
    /// length, so it said 3 files and 30 bytes here.
    #[test]
    fn stats_sum_the_per_version_totals() {
        let conn = db::open_memory().unwrap();
        seed_versions(
            &conn,
            "u",
            &[
                (
                    1,
                    "current",
                    2,
                    10,
                    &[
                        ("docs", 0, "dir"),
                        ("docs/a.txt", 10, "regular"),
                        ("docs/b.lnk", 20, "symlink"),
                    ],
                ),
                (2, "purged", 5, 50, &[]),
            ],
        );

        let stats = catalog_stats(&conn).unwrap();
        assert_eq!(
            stats,
            CatalogStats {
                units: 1,
                snapshots: 2,
                files: 2,
                total_size: 10,
                volumes: 0,
            }
        );
    }
}
