//! The recovery reader and compaction: `volume read-slices` and `volume
//! compact-read` (slices off a tape into staging), `volume compact-write`
//! and `volume compact-finish`. Moved unchanged out of `volume/write.rs` (finding A5).

use crate::error::IoAt;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tracing::{info, warn};

use crate::config::{Config, TapectlPaths};
use crate::db::queries;
use crate::error::{Result, TapectlError};
use crate::policy::coverage;
use crate::progress;
use crate::staging;
use crate::store::Store;
use crate::tape::contact::ContactSite;
use crate::tape::contact_runner::{Plain, Timings};
use crate::util::{HashingWriter, TruncatingWriter};

use super::binding;
use super::request::{WriteDrive, WriteFlags, WriteRequest};
use super::write::volume_write;

/// The log target the moved events keep: they were `volume::write`'s before
/// finding A5 moved them here, and an operator's log filter names that
/// target (the precedent is `tape::contact_runner::sweep`, item 343).
const LOG_TARGET: &str = "tapectl::volume::write";

/// Outcome of [`stream_verify_slice_to_staging`]. `write_positions.
/// sha256_on_volume` and `stage_slices.sha256_encrypted` have historically
/// been populated slightly differently across code paths, so a match
/// against EITHER is accepted — the same either-match `read_slices`/
/// `compact_read` always did, before or after streaming (issue #86).
enum SliceStreamOutcome {
    /// The streamed (true, unpadded) bytes matched one of the candidate
    /// hashes; `dest_path` now holds exactly those bytes.
    Verified,
    /// The streamed bytes matched none of the candidates; `dest_path` has
    /// already been removed.
    ChecksumMismatch { actual: String },
}

/// Stream the tape file at `position` into `dest_path`, trimming block
/// padding to `true_len` bytes as they arrive — never materializing a whole
/// encrypted slice in RAM (the same OOM shape #85 fixed for restore; this
/// is that fix for `read_slices`/`compact_read`, issue #86). Compares the
/// resulting hash against `expected_hashes` (a match against ANY of them is
/// accepted) and reports the verdict via [`SliceStreamOutcome`].
///
/// On anything other than a clean match — a checksum mismatch, or a tape
/// read error propagated as `Err` — `dest_path` is removed before
/// returning. Streaming writes bytes to `dest_path` as they arrive, so by
/// the time a mismatch or error is discovered, a corrupt/partial (or,
/// on a read error, merely empty) file may already sit there; the old
/// buffered code could check the hash before ever calling `fs::write`, so
/// this cleanup is what keeps the "no corrupt file left in staging"
/// invariant that check-then-write used to give for free.
///
/// The verdict/cleanup logic is centralized HERE rather than inlined in
/// each of `read_slices`/`compact_read` because both share it verbatim, one
/// call per slice — mirrors `restore.rs::restore_one_slice_inner`'s pass 1
/// (`TruncatingWriter` over a `HashingWriter` over the destination file).
/// `read_slices`/`compact_read` themselves now take `&mut dyn Store` too
/// (ADR-0006, C7): the seam is at the entry point, so `MemStore` drives the
/// real functions directly — no store-shaped inner twin needed here.
fn stream_verify_slice_to_staging(
    store: &mut dyn Store,
    position: u32,
    true_len: u64,
    expected_hashes: &[&str],
    dest_path: &Path,
) -> Result<SliceStreamOutcome> {
    let file = fs::File::create(dest_path).at("create", dest_path)?;
    let mut bounded = TruncatingWriter::new(HashingWriter::new(&file), true_len);
    // Issue #386: every byte off the tape counts toward the caller's phase.
    let read_result = store.read_file(position, &mut progress::CountingWriter(&mut bounded));
    let actual = bounded.into_inner().finalize_hex();

    if let Err(e) = read_result {
        drop(file); // close dest_path's handle before the removal
        let _ = fs::remove_file(dest_path);
        return Err(e);
    }

    if expected_hashes.iter().any(|h| *h == actual) {
        // A-1 (#613): durable, with its directory entry, before it is called
        // verified, as `stage create` makes each slice (#409). `volume
        // rewrite` erases the source once its staged slices verify, and a
        // read-back the page cache serves proves nothing after a power loss.
        if let Err(e) = crate::staging::make_durable(&file, dest_path) {
            drop(file);
            let _ = fs::remove_file(dest_path);
            return Err(e);
        }
        Ok(SliceStreamOutcome::Verified)
    } else {
        drop(file);
        let _ = fs::remove_file(dest_path);
        Ok(SliceStreamOutcome::ChecksumMismatch { actual })
    }
}

/// One slice a recovery read (`read-slices`, `compact-read`) is to pull off
/// a tape, as the catalog records it.
#[derive(Debug)]
pub(crate) struct RecoverySlice {
    /// The tape file position (`write_positions.position`, text in the catalog).
    position: String,
    sha_on_volume: String,
    pub(crate) encrypted_bytes: i64,
    sha_encrypted: String,
    pub(crate) stage_set_id: i64,
    pub(crate) slice_id: i64,
    /// The snapshot version this slice belongs to.
    version: i64,
}

impl RecoverySlice {
    /// Columns in this order: `wp.position, wp.sha256_on_volume,
    /// ss.encrypted_bytes, ss.sha256_encrypted, ss.stage_set_id, ss.id,
    /// sn.version`.
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            position: row.get(0)?,
            sha_on_volume: row.get(1)?,
            encrypted_bytes: row.get(2)?,
            sha_encrypted: row.get(3)?,
            stage_set_id: row.get(4)?,
            slice_id: row.get(5)?,
            version: row.get(6)?,
        })
    }

    /// The tape file the catalog records this slice at, on volume `label`:
    /// a position that is not a file number is a damaged catalog row,
    /// refused by name (R9), never read as file 0.
    fn file(&self, label: &str) -> Result<u32> {
        self.position.parse().map_err(|_| {
            TapectlError::Other(format!(
                "the catalog records a slice of stage set {} (stage slice {}) at tape position \
                 \"{}\" on {label}, which is not a file number: the catalog row is damaged. \
                 Nothing was read from the tape",
                self.stage_set_id, self.slice_id, self.position
            ))
        })
    }

    /// The hashes the slice may legitimately read back as: what the volume
    /// recorded for the position, or what staging recorded for the file.
    fn expected_hashes(&self) -> [&str; 2] {
        [self.sha_on_volume.as_str(), self.sha_encrypted.as_str()]
    }
}

/// The live slices of `volume_id`, in tape order: those of a completed write
/// whose snapshot is neither `reclaimable` nor `purged`. The one selection
/// `compact-read` stages and `volume rewrite` plans against (issue #483), so
/// the rewrite's preflight and the read it then runs cannot disagree about
/// what is live.
pub(crate) fn live_recovery_slices(
    conn: &Connection,
    volume_id: i64,
) -> Result<Vec<RecoverySlice>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT wp.position, wp.sha256_on_volume,
                ss.encrypted_bytes, ss.sha256_encrypted, ss.stage_set_id, ss.id as slice_id,
                s.version
         FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         JOIN stage_slices ss ON ss.id = wp.stage_slice_id
         JOIN stage_sets sts ON sts.id = w.stage_set_id
         JOIN snapshots s ON s.id = sts.snapshot_id
         WHERE w.volume_id = ?1 AND {holds_w} AND wp.status = 'written'
           AND s.status NOT IN ('reclaimable', 'purged')
         ORDER BY CAST(wp.position AS INTEGER)",
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let slices = stmt
        .query_map(params![volume_id], RecoverySlice::from_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(slices)
}

/// What a recovery read has put into staging so far (issue #474), so that a
/// read which does not finish — a checksum mismatch, a tape error, a signal,
/// a catalog error — can put staging back as it found it. A slice file with
/// a `staging_path` on a set that stays `cleaned` is invisible to `stage
/// clean` (which selects `staged` and `failed` sets) and to `stage
/// list`, so it would be ciphertext on the staging device nothing names.
#[derive(Default)]
struct StagedRun {
    files: Vec<StagedSlice>,
}

impl StagedRun {
    /// Record `path` as the staged file of `slice_id`: this run's list first,
    /// then the catalog row, so a failed UPDATE is still undone. A slice the
    /// per-slice release had released is staged again, so its `released_at`
    /// is cleared with it (#478; `layout-session.md` "Per-slice release":
    /// `volume read-slices` that stages a released slice again clears its
    /// `released_at`), as the remedy of a released slice a write would plan
    /// (X18) needs.
    fn record(
        &mut self,
        conn: &Connection,
        slice_id: i64,
        stage_set_id: i64,
        path: &Path,
    ) -> Result<()> {
        let (prior, prior_released_at): (Option<String>, Option<String>) = conn.query_row(
            "SELECT staging_path, released_at FROM stage_slices WHERE id = ?1",
            params![slice_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        self.files.push(StagedSlice {
            slice_id,
            stage_set_id,
            path: path.to_path_buf(),
            prior,
            prior_released_at,
        });
        conn.execute(
            "UPDATE stage_slices SET staging_path = ?1, released_at = NULL WHERE id = ?2",
            params![path.to_string_lossy().to_string(), slice_id],
        )?;
        Ok(())
    }

    /// Unlink what this run wrote and put each slice's `staging_path` back
    /// to what it was before — `NULL` for a released set, which is the case
    /// that matters. Only the files of `sets` when given, otherwise all.
    /// Best-effort and silent about what it cannot do beyond a warning: it
    /// runs on an error path, and the error that got it here is the one the
    /// operator needs to read.
    fn undo(&mut self, conn: &Connection, sets: Option<&HashSet<i64>>) {
        let (undo, keep): (Vec<StagedSlice>, Vec<StagedSlice>) = std::mem::take(&mut self.files)
            .into_iter()
            .partition(|f| sets.is_none_or(|s| s.contains(&f.stage_set_id)));
        self.files = keep;
        unstage(conn, &undo);
    }
}

/// Unlink each slice file a staging read wrote and put each slice's
/// `staging_path` and `released_at` back to what they were before the read
/// recorded it: `NULL` and the release for a slice the per-slice release had
/// released, which is the case that matters. The one undo of a staging
/// read's rows, for a read that fails ([`StagedRun::undo`]) and for a
/// `volume rewrite` that refuses after its read (review 14 W1: an undo that
/// put back the path alone left a released slice with neither, and its set
/// read as one with a staged file missing). Best-effort and silent about
/// what it cannot do beyond a warning: it runs on an error path, and the
/// error that got it here is the one the operator needs to read.
pub(crate) fn unstage(conn: &Connection, staged: &[StagedSlice]) {
    for f in staged {
        match fs::remove_file(&f.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(target: LOG_TARGET,
                path = %f.path.display(),
                error = %e,
                "could not remove a staged slice a failed read had written; \
                 `tapectl stage clean` removes it once it is old enough"
            ),
        }
        // A prior path equal to this run's own is the file just removed
        // (an earlier read into the same directory), so it goes too.
        let restored = f.prior.as_deref().filter(|p| Path::new(p) != f.path);
        if let Err(e) = conn.execute(
            "UPDATE stage_slices SET staging_path = ?1, released_at = ?3 WHERE id = ?2",
            params![restored, f.slice_id, f.prior_released_at],
        ) {
            warn!(target: LOG_TARGET,
                slice_id = f.slice_id,
                error = %e,
                "could not restore a slice's staging_path after a failed read"
            );
        }
    }
}

/// Remove `dir` if nothing is in it — the directory a failed recovery read
/// made for itself.
fn remove_dir_if_empty(dir: &Path) {
    let _ = fs::remove_dir(dir);
}

/// Refuse a recovery read whose ciphertext the staging directory cannot
/// hold (issue #474). The need is exact — the slices' recorded encrypted
/// sizes, less the files already sitting where they will be written — so
/// this is a refusal naming the figures, not the "may not fit" question
/// `stage create` asks about an estimate. Checked before the first slice is
/// read, so a full staging directory costs no tape time.
pub(crate) fn check_recovery_read_space(
    staging_dir: &Path,
    slice_dir: &Path,
    slices: &[RecoverySlice],
    what: &str,
) -> Result<()> {
    let needed: i64 = slices
        .iter()
        .map(|s| {
            let already = fs::metadata(slice_dir.join(format!("slice_{}.dat", s.slice_id)))
                .map(|m| m.len() as i64)
                .unwrap_or(0);
            (s.encrypted_bytes - already).max(0)
        })
        .sum();
    let free = match staging::staging_free_bytes(staging_dir) {
        Ok(free) => i64::try_from(free).unwrap_or(i64::MAX),
        Err(e) => {
            warn!(target: LOG_TARGET,
                dir = %staging_dir.display(),
                error = %e,
                "could not read the free space of the staging directory; reading without a space check"
            );
            return Ok(());
        }
    };
    if free >= needed {
        return Ok(());
    }
    use crate::util::format_bytes_binary as fmt;
    Err(TapectlError::Other(format!(
        "refusing to read {what} into staging: staging directory {} has {} free and the \
         slices need {}. Nothing was read. `tapectl stage list` shows what staging \
         holds, and `tapectl stage clean` frees what is already on tape; or point \
         `[staging] directory` at a larger filesystem",
        staging_dir.display(),
        fmt(free),
        fmt(needed),
    )))
}

/// Read encrypted slices for a unit from a volume into staging.
/// After this, use `volume write` to write them to a destination tape
/// with the full self-describing volume layout.
///
/// Position-based, driven entirely from `write_positions` (DB), not the
/// on-tape index — unaffected by the v2 index relocation
/// (`v2-open-questions.md` §2.7).
///
/// `version` names the one snapshot version to read (issue #474). Without
/// it every version of the unit on the volume is read except those marked
/// `reclaimable` or `purged` — the ones the operator has said they no longer
/// want, as `compact_read` skips them; naming one explicitly reads it.
///
/// Takes an already-open `store` (ADR-0006) rather than a device path — the
/// caller opens `TapeStore::open_read`, so this function is directly
/// unit-testable against a `MemStore` fixture.
pub fn read_slices(
    conn: &Connection,
    config: &Config,
    from_label: &str,
    unit_name: &str,
    version: Option<i64>,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<ReadSlicesReport> {
    // The source volume, looked up twice — once here only so the contact
    // can name it, and once inside where the refusal it produces is the
    // documented `VolumeNotFound`. An absent row is not an absent contact:
    // by the time this seam runs, the caller has already opened the device
    // and read the MAM, so a tape was in a drive whether or not the label
    // resolves — which is exactly why `volume_id` is nullable.
    let from_vol_id: Option<i64> = queries::volume_id(conn, from_label)?;
    // The post-command health reading (issue #320), on every outcome, and
    // (issue #386) this read's phases, recorded when the volume resolved and
    // drained when it did not (issue #650 D3), never left for a later
    // command in this process to record under its own label.
    site.run(
        conn,
        from_vol_id,
        Timings::VolumeOrDrain("volume read-slices"),
        |_| {
            read_slices_contacted(
                conn,
                config,
                from_label,
                unit_name,
                version,
                store,
                site.medium_serial(),
            )
        },
        &mut Plain,
    )
}

/// What a recovery read can refuse from the catalog alone, asked before the
/// drive is reached (review 15 #39, X4-1; #406's rule for the restore
/// family): an unknown source label is `VolumeNotFound`, and, for
/// `read-slices`, an unknown unit is `UnitNotFound`. The in-contact checks
/// stay as they are; this only moves a typo's refusal ahead of the contact.
pub fn refuse_before_tape(conn: &Connection, label: &str, unit_name: Option<&str>) -> Result<()> {
    queries::volume_id(conn, label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(label.to_string()))?;
    if let Some(unit_name) = unit_name {
        queries::get_unit_by_name(conn, unit_name)?
            .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;
    }
    Ok(())
}

/// The source volume of a recovery read, corroborated at contact before a
/// single slice is read (ADR-0012, issue #193): slices read off the wrong
/// tape would fail their sha256 one at a time with no word about WHY; this
/// says it once, up front. A tape this tapectl cannot read is refused from
/// the same File 0 (#476).
fn recovery_source(
    conn: &Connection,
    label: &str,
    store: &mut dyn Store,
    medium_serial: Option<&str>,
) -> Result<i64> {
    let volume_id = queries::volume_id(conn, label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(label.to_string()))?;
    let medium = binding::MediumFacts::new(
        medium_serial.map(str::to_string),
        binding::read_file0_facts(store).readable()?,
    );
    binding::corroborate_volume(conn, volume_id, label, &medium)?;
    Ok(volume_id)
}

/// `dir` under the staging directory, made once the staging directory is
/// shown to hold `slices` ([`check_recovery_read_space`], issue #474 and
/// SIMPLIFY-1): before the first slice is read, not after the staging
/// directory has filled.
fn recovery_dir(
    config: &Config,
    dir: &str,
    slices: &[RecoverySlice],
    what: &str,
) -> Result<PathBuf> {
    let staging_dir = Path::new(&config.staging.directory);
    let dir = staging_dir.join(dir);
    fs::create_dir_all(staging_dir).at("make the staging folder", staging_dir)?;
    check_recovery_read_space(staging_dir, &dir, slices, what)?;
    fs::create_dir_all(&dir).at("make the folder", &dir)?;
    Ok(dir)
}

/// [`read_slices`] minus the contact bookkeeping.
fn read_slices_contacted(
    conn: &Connection,
    config: &Config,
    from_label: &str,
    unit_name: &str,
    version: Option<i64>,
    store: &mut dyn Store,
    medium_serial: Option<&str>,
) -> Result<ReadSlicesReport> {
    let from_vol_id = recovery_source(conn, from_label, store, medium_serial)?;

    // Look up unit
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Find write positions for this unit on the source volume. Issue #474:
    // one version when `--version` names it; otherwise the versions still
    // wanted — a `reclaimable` or `purged` one is the operator's "drop this
    // when the volume is compacted", and reading it back to write it again
    // would undo that.
    let mut stmt = conn.prepare(
        "SELECT wp.position, wp.sha256_on_volume,
                ss.encrypted_bytes, ss.sha256_encrypted, ss.stage_set_id,
                ss.id as slice_db_id, sn.version
         FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         JOIN stage_slices ss ON ss.id = wp.stage_slice_id
         JOIN stage_sets sts ON sts.id = w.stage_set_id
         JOIN snapshots sn ON sn.id = sts.snapshot_id
         WHERE w.volume_id = ?1 AND sn.unit_id = ?2 AND wp.status = 'written'
           AND CASE WHEN ?3 IS NULL THEN sn.status NOT IN ('reclaimable', 'purged')
                    ELSE sn.version = ?3 END
         ORDER BY CAST(wp.position AS INTEGER)",
    )?;
    let source_slices: Vec<RecoverySlice> = stmt
        .query_map(
            params![from_vol_id, unit.id, version],
            RecoverySlice::from_row,
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if source_slices.is_empty() {
        let message = match version {
            Some(v) => {
                format!("no slices for unit \"{unit_name}\" version {v} on volume \"{from_label}\"")
            }
            None => {
                // Say so when the unit IS on the volume and only the filter
                // hid it, so the operator is not left wondering.
                let hidden: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM write_positions wp
                     JOIN writes w ON w.id = wp.write_id
                     JOIN stage_sets sts ON sts.id = w.stage_set_id
                     JOIN snapshots sn ON sn.id = sts.snapshot_id
                     WHERE w.volume_id = ?1 AND sn.unit_id = ?2 AND wp.status = 'written'",
                    params![from_vol_id, unit.id],
                    |row| row.get(0),
                )?;
                if hidden > 0 {
                    format!(
                        "no slices to read for unit \"{unit_name}\" on volume \"{from_label}\": \
                         every version of it there is reclaimable or purged. Name one with \
                         `--version <N>` to read it anyway"
                    )
                } else {
                    format!("no slices for unit \"{unit_name}\" on volume \"{from_label}\"")
                }
            }
        };
        return Err(TapectlError::Other(message));
    }

    info!(target: LOG_TARGET,
        unit = unit_name,
        slices = source_slices.len(),
        "reading slices from {from_label}"
    );

    // Named by the unit's uuid: a unit name is plaintext metadata, and the
    // staging device holds none (ADR-0012 2026-10-06 item 4).
    let clone_dir = recovery_dir(
        config,
        &format!("clone-{from_label}-{}", unit.uuid),
        &source_slices,
        &format!("unit \"{unit_name}\" from volume \"{from_label}\""),
    )?;

    // Issue #474: the slices this run writes are undone, and nothing is
    // promoted, unless the whole read completes.
    let mut run = StagedRun::default();
    let outcome = read_recovery_slices(
        conn,
        store,
        from_label,
        OnMismatch::Stop {
            unit_name,
            version,
        },
        &source_slices,
        &clone_dir,
        &mut run,
    )
    .and_then(|tally| {
        // Restore stage_sets status so find_staged_data() picks them up.
        // Guard: only promote sets that were previously successfully staged.
        // One transaction: all of the sets or none of them.
        let tx = conn.unchecked_transaction()?;
        for ss_id in tally.read_per_set.keys() {
            tx.execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1 AND status IN ('staged', 'cleaned')",
                params![ss_id],
            )?;
        }
        tx.commit()?;
        Ok(tally)
    });
    let tally = match outcome {
        Ok(tally) => tally,
        Err(e) => {
            run.undo(conn, None);
            remove_dir_if_empty(&clone_dir);
            return Err(e);
        }
    };

    info!(target: LOG_TARGET,
        from = from_label,
        unit = unit_name,
        slices = tally.slices_read,
        "read-slices complete — data staged for volume write"
    );

    Ok(ReadSlicesReport {
        slices_read: tally.slices_read,
        bytes_read: tally.bytes_read,
        versions: tally.versions.into_iter().collect(),
    })
}

/// What a recovery read does with a slice that does not match its hash.
#[derive(Clone, Copy)]
enum OnMismatch<'a> {
    /// `volume read-slices`: the read stops there, an `Err`, and the caller
    /// takes back what it read. Names the unit (and `--version`) the read
    /// was asked for, for its progress and its stop.
    Stop {
        unit_name: &'a str,
        version: Option<i64>,
    },
    /// `volume compact-read` (and `volume compact`'s step 1, and `volume
    /// rewrite`'s read): the slice is skipped and counted, and the caller
    /// judges each set by what was read of it.
    SkipAndJudge,
}

/// What [`read_recovery_slices`] read.
struct RecoveryTally {
    slices_read: i64,
    bytes_read: i64,
    slices_skipped: i64,
    /// Slices verified this run, per stage set.
    read_per_set: std::collections::BTreeMap<i64, i64>,
    /// Stage sets one of whose slices did not match its hash.
    skipped_sets: std::collections::BTreeSet<i64>,
    /// The snapshot versions of the slices read.
    versions: std::collections::BTreeSet<i64>,
}

/// The slice loop of a recovery read: each slice off the tape into `dir`,
/// hashed as it streams, its path recorded in `run`. A slice that does not
/// match its hash is handled as `on_mismatch` says; everything else that
/// goes wrong (a tape error, a signal, the catalog) is an `Err`. Promotes
/// nothing — the caller does that once this returns, and undoes `run` when
/// it does not.
#[allow(clippy::too_many_arguments)]
fn read_recovery_slices(
    conn: &Connection,
    store: &mut dyn Store,
    label: &str,
    on_mismatch: OnMismatch<'_>,
    slices: &[RecoverySlice],
    dir: &Path,
    run: &mut StagedRun,
) -> Result<RecoveryTally> {
    let mut tally = RecoveryTally {
        slices_read: 0,
        bytes_read: 0,
        slices_skipped: 0,
        read_per_set: Default::default(),
        skipped_sets: Default::default(),
        versions: Default::default(),
    };
    // Every position is a file number before the tape is read (R9).
    let files = slices
        .iter()
        .map(|s| s.file(label))
        .collect::<Result<Vec<u32>>>()?;
    let phase = progress::phase(
        "read",
        Some(slices.iter().map(|s| s.encrypted_bytes.max(0) as u64).sum()),
    );
    let slice_count = slices.len();
    for (slice, &pos) in slices.iter().zip(&files) {
        let done = tally.slices_read + tally.slices_skipped;
        phase.item(match on_mismatch {
            OnMismatch::Stop { unit_name, .. } => {
                format!(
                    "{unit_name} slice {} of {slice_count} (file {pos})",
                    done + 1
                )
            }
            OnMismatch::SkipAndJudge => format!("slice {} of {slice_count} (file {pos})", done + 1),
        });
        // Issue #404: between slices. Nothing is promoted until the read
        // ends, so a stop leaves each stage set as it was — and, since issue
        // #474, takes back the slices already read.
        crate::signal::check(|| match on_mismatch {
            OnMismatch::Stop { unit_name, version } => {
                let again = match version {
                    Some(v) => format!(
                        "tapectl volume read-slices {unit_name} --from {label} \
                         --version {v}"
                    ),
                    None => {
                        format!("tapectl volume read-slices {unit_name} --from {label}")
                    }
                };
                format!(
                    "volume read-slices stopped after {done} of {slice_count} slices of \
                     \"{unit_name}\"; nothing was promoted for writing and the slices already \
                     read were removed from staging. Run `{again}` again."
                )
            }
            OnMismatch::SkipAndJudge => format!(
                "volume compact-read stopped after {done} of {slice_count} slices of \"{label}\"; \
                 nothing was promoted for writing and the slices already read were removed \
                 from staging. Run `tapectl volume compact-read {label}` again."
            ),
        })?;
        let slice_path = dir.join(format!("slice_{}.dat", slice.slice_id));

        match stream_verify_slice_to_staging(
            store,
            pos,
            slice.encrypted_bytes as u64,
            &slice.expected_hashes(),
            &slice_path,
        )? {
            SliceStreamOutcome::Verified => {}
            SliceStreamOutcome::ChecksumMismatch { actual } => match on_mismatch {
                OnMismatch::Stop { .. } => {
                    return Err(TapectlError::Other(format!(
                        "checksum mismatch reading slice at position {pos} from {label}: \
                         got {actual}, expected {} (or {})",
                        slice.sha_on_volume, slice.sha_encrypted
                    )));
                }
                OnMismatch::SkipAndJudge => {
                    warn!(target: LOG_TARGET,
                        position = pos,
                        slice_id = slice.slice_id,
                        actual = %actual,
                        expected_a = %slice.sha_on_volume,
                        expected_b = %slice.sha_encrypted,
                        "checksum mismatch — skipping slice"
                    );
                    tally.slices_skipped += 1;
                    tally.skipped_sets.insert(slice.stage_set_id);
                    continue;
                }
            },
        }

        // Update staging_path so volume_write can find this slice
        run.record(conn, slice.slice_id, slice.stage_set_id, &slice_path)?;

        *tally.read_per_set.entry(slice.stage_set_id).or_insert(0) += 1;
        tally.versions.insert(slice.version);
        tally.bytes_read += slice.encrypted_bytes;
        tally.slices_read += 1;
        match on_mismatch {
            OnMismatch::Stop { .. } => info!(target: LOG_TARGET,
                position = pos,
                slice_id = slice.slice_id,
                "read slice from source"
            ),
            OnMismatch::SkipAndJudge => {
                info!(target: LOG_TARGET, position = pos, slice_id = slice.slice_id, "read live slice")
            }
        }
    }
    phase.done();
    Ok(tally)
}

#[derive(Debug, Default)]
pub struct ReadSlicesReport {
    pub slices_read: i64,
    pub bytes_read: i64,
    /// The snapshot versions the slices belonged to, ascending (issue #474).
    pub versions: Vec<i64>,
}

#[derive(Debug, Default)]
pub struct CompactReadReport {
    pub slices_read: i64,
    pub bytes_read: i64,
    pub slices_skipped: i64,
    /// The stage sets this read promoted to `staged` (every slice of each
    /// was read and verified), ascending — the set `volume rewrite` holds
    /// and writes (issue #483).
    pub staged_sets: Vec<i64>,
    /// Every slice file this read wrote, with the `staging_path` it replaced
    /// — what `volume rewrite` re-reads from the staging disk before it
    /// destroys anything, and puts back if it then refuses (issue #483).
    pub staged: Vec<StagedSlice>,
}

/// One slice file a staging read (`compact-read`, `read-slices`) wrote
/// into staging, and what its `stage_slices` row said before the read
/// recorded it: what [`unstage`] puts back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSlice {
    pub slice_id: i64,
    pub stage_set_id: i64,
    pub path: PathBuf,
    /// `stage_slices.staging_path` before this read recorded `path`.
    pub prior: Option<String>,
    /// `stage_slices.released_at` before this read cleared it (#478).
    pub prior_released_at: Option<String>,
}

/// Compact-read: read live encrypted slices from a volume to staging.
/// "Live" means the snapshot is NOT reclaimable or purged.
///
/// Takes an already-open `store` (ADR-0006) rather than a device path — the
/// caller opens `TapeStore::open_read`, so this function is directly
/// unit-testable against a `MemStore` fixture.
pub fn compact_read(
    conn: &Connection,
    config: &Config,
    label: &str,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<CompactReadReport> {
    // The operation travels with the SITE, not as a constant here: this one
    // function serves two commands. `volume compact-read` records
    // `Operation::VolumeCompactRead`; the interactive `volume compact`
    // records `Operation::VolumeCompact` for its step 1, and makes a second,
    // separate contact through `volume_write` for step 2 — which is
    // physically what happens, because the read-only store must close before
    // the same device can be opened for writing.
    let volume_id: Option<i64> = queries::volume_id(conn, label)?;
    // The post-command health reading (issue #320), on every outcome — for
    // `volume compact` this is step 1's contact; step 2's write contact
    // takes its own through `volume_write`. Issue #386: this read's phases,
    // on every outcome, recorded when the volume resolved — under the
    // command this contact is, as its row names it (`volume compact-read`,
    // `volume compact`, `volume rewrite`; issue #650 D2) — and drained when
    // it did not (issue #650 D3).
    site.run(
        conn,
        volume_id,
        Timings::VolumeOrDrain(site.operation().as_str()),
        |_| compact_read_contacted(conn, config, label, store, site.medium_serial()),
        &mut Plain,
    )
}

/// [`compact_read`] minus the contact bookkeeping.
fn compact_read_contacted(
    conn: &Connection,
    config: &Config,
    label: &str,
    store: &mut dyn Store,
    medium_serial: Option<&str>,
) -> Result<CompactReadReport> {
    // `compact-read` is a contact issue #193 did not name — it reads slices
    // off a tape by position exactly as `read-slices` does, and is wired
    // with it.
    let volume_id = recovery_source(conn, label, store, medium_serial)?;

    // Find live slices (snapshots not reclaimable/purged)
    let live_slices = live_recovery_slices(conn, volume_id)?;

    if live_slices.is_empty() {
        return Err(TapectlError::Other(format!(
            "no live slices on volume \"{label}\""
        )));
    }

    refuse_runs_that_do_not_join(conn, config, label, &live_slices)?;

    // `volume compact`'s step 1 is this same read (SIMPLIFY-1).
    let compact_dir = recovery_dir(
        config,
        &format!("compact-{label}"),
        &live_slices,
        &format!("the live slices of \"{label}\""),
    )?;

    // Issue #474: as for `read-slices`, a read that does not finish takes
    // back the slices it wrote.
    let mut run = StagedRun::default();
    let tally = match read_recovery_slices(
        conn,
        store,
        label,
        OnMismatch::SkipAndJudge,
        &live_slices,
        &compact_dir,
        &mut run,
    ) {
        Ok(tally) => tally,
        Err(e) => {
            run.undo(conn, None);
            remove_dir_if_empty(&compact_dir);
            return Err(e);
        }
    };

    // Restore stage_sets status so find_staged_data() picks them up.
    // Guard: only promote sets that were previously successfully staged.
    //
    // Issue #474: and only sets every slice of which the volume holds was
    // read and verified THIS run. A set with a skipped slice promoted to
    // `staged` is a set `volume write` refuses to write — its skipped slice
    // has no staged file (#402) — and the remedy it then names is a read from
    // this same volume. It stays as it was (`cleaned`), and the slices that
    // were read for it are taken back. A range holds a run of its set, never
    // all of it (item 122): what the volume holds of the set is what must have
    // been read (ADR-0012 item 288 over item 133), and the slices it does not
    // hold are staged by whatever holds them (T5.3).
    let decided = (|| -> Result<(Vec<i64>, std::collections::BTreeSet<i64>)> {
        let mut left_alone = tally.skipped_sets.clone();
        let mut whole = Vec::new();
        for (ss_id, read) in &tally.read_per_set {
            let held = live_slices
                .iter()
                .filter(|s| s.stage_set_id == *ss_id)
                .count() as i64;
            if tally.skipped_sets.contains(ss_id) || *read != held {
                left_alone.insert(*ss_id);
            } else {
                whole.push(*ss_id);
            }
        }
        let tx = conn.unchecked_transaction()?;
        for ss_id in &whole {
            tx.execute(
                "UPDATE stage_sets SET status = 'staged' WHERE id = ?1 AND status IN ('staged', 'cleaned')",
                params![ss_id],
            )?;
        }
        tx.commit()?;
        Ok((whole, left_alone))
    })();
    let (whole, left_alone) = match decided {
        Ok(decided) => decided,
        Err(e) => {
            run.undo(conn, None);
            remove_dir_if_empty(&compact_dir);
            return Err(e);
        }
    };
    if !left_alone.is_empty() {
        run.undo(conn, Some(&left_alone.iter().copied().collect()));
        remove_dir_if_empty(&compact_dir);
        let mut message = if tally.slices_skipped > 0 {
            format!(
                "compact-read \"{label}\": {} slice(s) skipped due to checksum mismatch \
                 ({} read successfully) — investigate before proceeding with compact-write.",
                tally.slices_skipped, tally.slices_read,
            )
        } else {
            format!(
                "compact-read \"{label}\": {} stage set(s) were not read in full from the \
                 slices this volume holds of them — investigate before proceeding with \
                 compact-write.",
                left_alone.len(),
            )
        };
        if !whole.is_empty() {
            message.push_str(&format!(
                "\n{} stage set(s) read in full were staged.",
                whole.len()
            ));
        }
        message.push_str(&format!(
            "\nNOT staged — a slice of each could not be read from \"{label}\"; each stays as it \
             was, and what was read for it was removed:"
        ));
        for ss_id in &left_alone {
            message.push_str(&unpromoted_set_line(conn, *ss_id, volume_id)?);
        }
        return Err(TapectlError::Other(message));
    }

    info!(target: LOG_TARGET,
        label = label,
        slices = tally.slices_read,
        "compact-read complete"
    );

    let mut staged_sets = whole;
    staged_sets.sort_unstable();
    Ok(CompactReadReport {
        slices_read: tally.slices_read,
        bytes_read: tally.bytes_read,
        slices_skipped: tally.slices_skipped,
        staged_sets,
        staged: run.files,
    })
}

/// Refuse, before anything is read, a read that would leave one staging with
/// runs of slices that do not join (T5.3; ADR-0012 item 122): the slices
/// `live` holds of a set, with those of it already staged, are planned as
/// the write would plan them once this read has staged them, and the ones
/// the write plans must be one unbroken run, because a destination holds at
/// most one unbroken range of a stage set and writes the run it was staged
/// as. The plan is the write's own rule, [`coverage::owed_run_carried`]
/// (#641, ADR-0012 item 344): the volumes the set is carried from are
/// `label` and those whose `compact-LABEL` staging holds its slices, each
/// planned as holding nothing; the run is from the lowest owed slice to the
/// highest, a staged slice between them included, and with no run (a set no
/// sealed range marks) the write plans every slice. A slice already staged
/// that the write would not plan (its copies meet the floor and no source
/// carries it) cannot break the run (#598 8-C2). Names the staging.
fn refuse_runs_that_do_not_join(
    conn: &Connection,
    config: &Config,
    label: &str,
    live: &[RecoverySlice],
) -> Result<()> {
    let sets: std::collections::BTreeSet<i64> = live.iter().map(|s| s.stage_set_id).collect();
    for set in sets {
        let (unit_uuid, unit_status): (String, String) = conn.query_row(
            "SELECT u.uuid, u.status FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id WHERE ss.id = ?1",
            params![set],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let unit = queries::get_unit_by_uuid(conn, &unit_uuid)?
            .ok_or_else(|| TapectlError::UnitNotFound(unit_uuid.clone()))?;
        let resolved = crate::policy::resolve(conn, config, &unit)?;
        let staged: Vec<(i64, i64, String)> = conn
            .prepare(
                "SELECT id, slice_number, staging_path FROM stage_slices
                 WHERE stage_set_id = ?1 AND staging_path IS NOT NULL",
            )?
            .query_map(params![set], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        // The set's staging once this read has staged its slices: slice id
        // to slice number.
        let mut after: std::collections::BTreeMap<i64, i64> =
            staged.iter().map(|(id, n, _)| (*id, *n)).collect();
        for s in live.iter().filter(|s| s.stage_set_id == set) {
            after.insert(
                s.slice_id,
                conn.query_row(
                    "SELECT slice_number FROM stage_slices WHERE id = ?1",
                    params![s.slice_id],
                    |r| r.get(0),
                )?,
            );
        }
        let sources = coverage::carrying_sources(
            conn,
            staged
                .iter()
                .filter_map(|(_, _, path)| coverage::carried_from_label(path))
                .chain(std::iter::once(label)),
        )?;
        let staged_ids: std::collections::BTreeSet<i64> = after.keys().copied().collect();
        let run = coverage::owed_run_carried(
            conn,
            config,
            &resolved,
            &unit_status,
            set,
            &coverage::CarriedFrom {
                sources: &sources,
                staged: &staged_ids,
            },
        )?;
        let numbers: std::collections::BTreeSet<i64> = after
            .into_values()
            .filter(|n| run.is_none_or(|r| (r.first..=r.last).contains(n)))
            .collect();
        let (Some(first), Some(last)) = (numbers.iter().next(), numbers.iter().next_back()) else {
            continue;
        };
        if (last - first + 1) as usize == numbers.len() {
            continue;
        }
        let (unit, version): (String, i64) = conn.query_row(
            "SELECT u.name, s.version FROM stage_sets ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             JOIN units u ON u.id = s.unit_id WHERE ss.id = ?1",
            params![set],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        return Err(TapectlError::Other(format!(
            "volume compact-read refused: with the slices of \"{label}\", the staging of \
             \"{unit}\" v{version} would hold slices {} that do not join into one unbroken \
             stretch, and a volume holds at most one unbroken range of a stage set (ADR-0012 item \
             122). Compact the volume that holds the slices between them in the same \
             destination, or write what is staged first. Nothing was read or staged.",
            numbers
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(())
}

/// One line of `compact-read`'s account of a set it did not stage: the unit
/// and version, and the remedy — another sealed copy to read it from, or
/// the version staged again from source. Never names `failed_volume_id`, the
/// volume whose slice just failed to read (issue #474).
fn unpromoted_set_line(
    conn: &Connection,
    stage_set_id: i64,
    failed_volume_id: i64,
) -> Result<String> {
    let (unit_id, unit_name, unit_status, version): (i64, String, String, i64) = conn.query_row(
        "SELECT u.id, u.name, u.status, s.version FROM stage_sets ss
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         WHERE ss.id = ?1",
        params![stage_set_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let remedy = staging::incomplete_set_remedy(
        conn,
        unit_id,
        &unit_name,
        version,
        &unit_status,
        Some(failed_volume_id),
    )?;
    Ok(format!(
        "\n  {unit_name} v{version} (stage set {stage_set_id}):\n    remedy: {remedy}"
    ))
}

/// Compact-write: write staged compaction slices to destination volume.
/// Reuses the normal write pipeline — staged data from compact-read is
/// treated the same as any other staged data. `flags.assume_yes` answers
/// `volume_write`'s quiet-host pre-flight; `flags.force` is cleared.
pub fn compact_write<'c>(
    conn: &'c Connection,
    paths: &TapectlPaths,
    config: &Config,
    dest_label: &str,
    flags: WriteFlags,
    drive: WriteDrive<'c, '_>,
) -> Result<()> {
    // The normal volume_write picks up all staged data. `force` is not
    // exposed here (out of scope for #27, which is narrowly about
    // `VolumeCommands::Init`/`Write`) — a compaction destination that fails
    // contact discipline hard-refuses, same as `quick-archive` and
    // `collection run`, which pass `force: false` too.
    volume_write(
        conn,
        paths,
        config,
        WriteRequest::new(
            dest_label,
            WriteFlags {
                force: false,
                ..flags
            },
        ),
        drive,
    )
}

/// One unit affected by `compact_finish`'s retirement: its remaining
/// ADR-0004-eligible copy count with the source volume excluded, and the
/// evidence behind it (issue #99).
///
/// It is `destructive::RetireImpact` in a public wrapper, because
/// `compact_finish` retires a volume exactly like `volume_retire` does and
/// therefore consumes coverage the same way. `RetireImpact` itself is
/// `pub(crate)`, so this type carries the fields across rather than
/// re-deriving any of them.
#[derive(Debug)]
pub struct CompactFinishReport {
    pub unit_name: String,
    pub unit_status: String,
    /// ADR-0004-eligible copies this unit still has on some OTHER volume,
    /// across ANY snapshot. Display only — it is deliberately NOT what
    /// either consent tier reads (issue #147): see `RetireImpact::at_stake`
    /// for why a per-unit count cannot answer a per-version question.
    pub other_copies: i64,
    pub evidence: Vec<crate::policy::evidence::CoverageEvidence>,
}

/// Compact-finish: retire the source volume after compaction.
///
/// **Three gates, in this order, and the order is the ADR-0008 tier
/// order** (ADR-0012, issue #147 — this command shipped the tiers
/// inverted, prompting at zero and letting `--force` through):
///
/// 1. **Tier 3, absolute — unprotected live SLICES.** Any live slice on
///    this volume with no copy on another volume refuses outright. No flag
///    defeats it, and it runs first so that `--yes` can never reach it.
/// 2. **Tier 3, absolute — the last eligible COPY of a live version**
///    (`destructive::refuse_last_eligible_copy`, which takes no
///    `force` parameter at all). A different fact from gate 1 and neither
///    subsumes the other: gate 1 asks whether these BYTES exist on another
///    cartridge, gate 2 asks whether the CATALOG will still credit a copy
///    of that version afterwards. A slice can be safely duplicated while
///    the volume carrying it is the last eligible copy of some other
///    unit's version — and gate 1, which reads `write_positions`, sees
///    nothing of a unit whose stage set has no position rows at all.
/// 3. **Tier 2, overridable.** If the retirement leaves a live version
///    below its RESOLVED policy but above zero
///    (`destructive::below_policy_facts`), or leaves a unit the impact
///    analysis reads as zero-copy without gate 2 having fired, the
///    coverage facts are displayed and consent is required;
///    `--force`/`--yes` overrides, and a non-interactive session with
///    neither refuses rather than hanging.
///
/// Tier 1 (ADR-0004) is unchanged and never gates: evidence age for the
/// units that DO retain coverage is shown at the moment consent is asked.
///
/// Gate 1 asks [`coverage::sole_slices`], which reads a `range` write on
/// both sides (T5.3; ADR-0012 item 288 over item 133): a volume holding a
/// range is retired only when every slice of that range is held by another
/// eligible volume.
pub fn compact_finish(
    conn: &Connection,
    config: &crate::config::Config,
    label: &str,
    assume_yes: bool,
) -> Result<Vec<CompactFinishReport>> {
    // The volume, its lock, gate 1 (the slices held elsewhere) and the
    // impact analysis (`destructive::compact::plan_finish`).
    let finish = crate::destructive::compact::plan_finish(conn, label)?;

    // ADR-0008 TIER 3, gate 2 (ADR-0012, issue #147). Still before any
    // consent, and still with no `force` in scope to defeat it -- including
    // through the `compact` wrapper, which calls this as its step 3 with
    // `*force || yes` and must not be able to buy past the floor with it.
    finish.refuse_tier_three(conn)?;

    // ADR-0008 TIER 2 (issue #147).
    let tier = finish.tier(conn, config)?;

    let report: Vec<CompactFinishReport> = finish
        .impacts
        .iter()
        .map(|impact| CompactFinishReport {
            unit_name: impact.unit_name.clone(),
            unit_status: impact.unit_status.clone(),
            other_copies: impact.other_copies,
            evidence: impact.evidence.clone(),
        })
        .collect();

    let at_risk: Vec<&CompactFinishReport> =
        report.iter().filter(|u| u.other_copies == 0).collect();
    if let crate::destructive::Tier::Two { below_policy } = tier {
        let mut facts: Vec<String> = at_risk
            .iter()
            .map(|u| {
                format!(
                    "unit \"{}\" [{}] would have ZERO copies remaining after this retirement",
                    u.unit_name, u.unit_status
                )
            })
            .collect();
        facts.extend(below_policy);
        // ADR-0004 Tier 1: evidence age for the units that DO retain
        // coverage, shown at the moment consent is asked and never gating.
        let now = chrono::Utc::now().naive_utc();
        for unit in &report {
            if unit.other_copies != 0 {
                if let Some(line) =
                    crate::policy::evidence::describe(&unit.unit_name, &unit.evidence, now)
                {
                    facts.push(line);
                }
            }
        }
        crate::cli::consent::confirm(&finish.action, &facts, assume_yes)?;
    }

    // Retire volume + update cartridge atomically, both guards read again
    // inside the transaction (`destructive::compact::apply_finish`).
    crate::destructive::compact::apply_finish(conn, &finish)?;

    info!(target: LOG_TARGET, label = label, "compact-finish: volume retired");
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use crate::store::MemStore;
    use crate::tape::contact::Operation;

    use super::super::test_support::{
        direct_hash, fake_store, filler_at, loaded_fixture, mem_store_with_slice_at,
        seed_one_slice_fixture, site,
    };

    /// Issue #147 / ADR-0012: `compact-finish` shipped ADR-0008's tiers
    /// inverted — it prompted at zero coverage and let `--force` through,
    /// and it did not gate below-policy coverage at all. These prove the
    /// unprotected-SLICE refusal still comes first and absolutely, that the
    /// last-eligible-COPY floor is a second absolute refusal no flag
    /// reaches, that below-policy coverage now gates at Tier 2 where a flag
    /// does waive it, and that a non-interactive session refuses rather
    /// than hangs. Every test passes `assume_yes` or asserts the non-TTY
    /// refusal, so none can touch real stdin.
    mod compact_finish_consent {
        use super::*;
        use rusqlite::params;

        /// A source volume `L6-SRC` with `unitA`'s completed write on it,
        /// and — when `with_other_copy` — the same stage set completed to a
        /// sealed `L6-DST`, which is what makes the retirement safe. Every
        /// snapshot here is `reclaimable`, so the TIER-3 slice check finds
        /// nothing to complain about (it skips reclaimable/purged) and the
        /// Tier-2 unit check is reached in isolation. That divergence is
        /// the whole reason #147 exists.
        fn setup(with_other_copy: bool) -> Connection {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
                [],
            )
            .unwrap();
            let tid = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('u1', 'unitA', ?1, 'mtime_size', 1, 'active')",
                params![tid],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (?1, 1, 'full', 'reclaimable', '/src')",
                params![unit_id],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 VALUES (?1, 'staged', 524288)",
                params![snap_id],
            )
            .unwrap();
            let ss_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES ('L6-SRC', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let src = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss_id, snap_id, src],
            )
            .unwrap();
            if with_other_copy {
                conn.execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES ('L6-DST', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
                let dst = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, dst],
                )
                .unwrap();
            }
            conn
        }

        fn status_of(conn: &Connection, label: &str) -> String {
            conn.query_row(
                "SELECT status FROM volumes WHERE label = ?1",
                params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// The bug #147 names: a unit that ends with ZERO copies used to be
        /// retired silently, because the Tier-3 slice check skips
        /// reclaimable snapshots and nothing else looked. Tier 2, not the
        /// floor: every version in this fixture is RELEASED, so retiring
        /// the volume removes nothing ADR-0008 protects.
        #[test]
        fn zero_remaining_copies_now_refuses_without_consent() {
            let conn = setup(false);
            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", false)
                .expect_err("a unit dropping to zero copies must gate (ADR-0008 Tier 2)");
            assert!(err.to_string().contains("refused"), "got: {err}");
            assert_eq!(
                status_of(&conn, "L6-SRC"),
                "sealed",
                "a refused compact-finish must not retire the volume"
            );
        }

        /// Tier 2, and `--force`/`--yes` genuinely overrides it — because
        /// this fixture's versions are RELEASED (`reclaimable`), which is
        /// the operator having already given them up. Change that one word
        /// to `current` and the same call is refused outright:
        /// `tier3_refuses_the_last_eligible_copy_of_a_live_version` below
        /// is exactly that test.
        #[test]
        fn assume_yes_overrides_the_gate_when_every_version_is_released() {
            let conn = setup(false);
            compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect("--yes must override a Tier-2 gate");
            assert_eq!(status_of(&conn, "L6-SRC"), "retired");
        }

        /// The ordinary case is untouched: every affected unit keeps a copy,
        /// so no gate is reached and no consent is needed. This is what the
        /// mhvtl lifecycle suite and `tests/integration.rs` exercise, both
        /// of which run with stdin closed and no `--yes`.
        #[test]
        fn a_unit_that_keeps_a_copy_needs_no_consent_at_all() {
            let conn = setup(true);
            compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", false)
                .expect("no at-risk unit means no gate, exactly as before #147");
            assert_eq!(status_of(&conn, "L6-SRC"), "retired");
        }

        /// T5.3 (ADR-0012 item 288 over item 133): a source that also holds a
        /// range of another unit is retired only when every slice of the
        /// range is held by another eligible volume. Held by none, tier 3
        /// refuses outright whatever `--yes` says, nothing is retired and no
        /// event is logged; held elsewhere as a range, it retires.
        #[test]
        fn a_range_slice_with_no_other_holder_refuses_compact_finish_whatever_yes_says() {
            let conn = setup(true);
            conn.execute_batch(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                     SELECT 'u2', 'spanner', id, 'mtime_size', 1, 'active' FROM tenants;
                 INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                     SELECT id, 3, 'full', 'staged', '/src2' FROM units WHERE name = 'spanner';
                 INSERT INTO stage_sets (snapshot_id, status, slice_size)
                     SELECT s.id, 'staged', 524288 FROM snapshots s
                     JOIN units u ON u.id = s.unit_id WHERE u.name = 'spanner';
                 INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           sha256_plain, encrypted_bytes, sha256_encrypted)
                     SELECT ss.id, n.n, 1024, 'p' || n.n, 1024, 'e' || n.n
                     FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
                     JOIN units u ON u.id = s.unit_id,
                     (SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3) n
                     WHERE u.name = 'spanner';
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT ss.id, ss.snapshot_id, v.id, 'range'
                     FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id
                     JOIN units u ON u.id = s.unit_id, volumes v
                     WHERE u.name = 'spanner' AND v.label = 'L6-SRC';
                 INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                              sha256_on_volume)
                     SELECT w.id, sl.id, CAST(7 + sl.slice_number AS TEXT),
                            CASE WHEN sl.slice_number <= 2 THEN 'written' ELSE 'pending' END,
                            CASE WHEN sl.slice_number <= 2 THEN sl.sha256_encrypted END
                     FROM writes w JOIN stage_slices sl ON sl.stage_set_id = w.stage_set_id
                     WHERE w.status = 'range';",
            )
            .unwrap();
            let events: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();

            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect_err("a range slice no other volume holds is refused outright");
            let text = err.to_string();
            assert!(
                text.contains(
                    "cannot retire \"L6-SRC\": 2 live slice(s) have no copy on another volume"
                ) && text.contains("spanner slice 1")
                    && text.contains("spanner slice 2"),
                "{text}"
            );
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");
            let after: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .unwrap();
            assert_eq!(after, events, "nothing was logged");

            // Another eligible volume holds the same two slices as a range of
            // its own: a copy elsewhere, so the gate passes.
            conn.execute_batch(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                     VALUES ('L6-OTH', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
                 INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     SELECT w.stage_set_id, w.snapshot_id, v.id, 'range'
                     FROM writes w, volumes v
                     WHERE w.status = 'range' AND w.volume_id <> v.id AND v.label = 'L6-OTH';
                 INSERT INTO write_positions (write_id, stage_slice_id, position, status,
                                              sha256_on_volume)
                     SELECT ow.id, wp.stage_slice_id, wp.position, 'written', wp.sha256_on_volume
                     FROM write_positions wp JOIN writes sw ON sw.id = wp.write_id
                     JOIN volumes sv ON sv.id = sw.volume_id AND sv.label = 'L6-SRC'
                     JOIN volumes ov ON ov.label = 'L6-OTH'
                     JOIN writes ow ON ow.volume_id = ov.id AND ow.stage_set_id = sw.stage_set_id
                     WHERE sw.status = 'range' AND wp.status = 'written';",
            )
            .unwrap();
            compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect("a range held elsewhere as a range is a copy");
            assert_eq!(status_of(&conn, "L6-SRC"), "retired");
        }

        /// The Tier-3 refusal stays FIRST and stays absolute — `--yes` must
        /// not reach it. Here the snapshot is live ('current'), so the slice
        /// check has something to find.
        #[test]
        fn the_tier_3_slice_refusal_still_wins_over_assume_yes() {
            let conn = setup(false);
            conn.execute(
                "UPDATE snapshots SET status = 'current' WHERE unit_id = 1",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           sha256_plain, encrypted_bytes, sha256_encrypted)
                 VALUES (1, 0, 1024, 'cafe', 1024, 'deadbeef')",
                [],
            )
            .unwrap();
            let slice_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position,
                                              sha256_on_volume, status)
                 VALUES (1, ?1, '5', 'deadbeef', 'written')",
                params![slice_id],
            )
            .unwrap();

            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect_err("no flag may defeat the Tier-3 refusal (ADR-0008)");
            assert!(
                err.to_string().contains("have no copy on another volume"),
                "the Tier-3 refusal must be the one that fired; got: {err}"
            );
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");
        }

        // ── The second Tier-3 floor (ADR-0012, issue #147) ──

        /// The same fixture with the version LIVE rather than released.
        /// Deliberately no `stage_slices`/`write_positions`, so gate 1 (the
        /// unprotected-slice check, which reads `write_positions`) finds
        /// nothing and the COPY floor is exercised in isolation. That
        /// divergence is not hypothetical: a unit whose stage set has no
        /// position rows is invisible to gate 1 entirely.
        fn setup_live(with_other_copy: bool) -> Connection {
            let conn = setup(with_other_copy);
            conn.execute("UPDATE snapshots SET status = 'current'", [])
                .unwrap();
            conn
        }

        #[test]
        fn tier3_refuses_the_last_eligible_copy_of_a_live_version() {
            let conn = setup_live(false);
            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", false)
                .expect_err("the last eligible copy of a live version must be refused");
            assert!(err.to_string().contains("LAST eligible copy"), "got: {err}");
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");
        }

        /// The trap issue #147 names explicitly: the `compact` wrapper
        /// calls this as step 3 with `*force || yes`, so the floor has to
        /// be undefeatable by that argument and not merely un-prompted.
        #[test]
        fn tier3_is_not_defeated_by_assume_yes() {
            let conn = setup_live(false);
            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect_err("no flag may defeat ADR-0008 Tier 3");
            let msg = err.to_string();
            assert!(msg.contains("no --force for this"), "got: {msg}");
            assert!(
                !msg.contains("refused: non-interactive session")
                    && !msg.contains("aborted, not confirmed"),
                "the floor's text must not look like a consent refusal, or the \
                 `compact` wrapper will offer --force as the way out: {msg}"
            );
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");
        }

        /// ADR-0008 Tier 2, the limb that did not exist: one copy left
        /// against the shipped `min_copies = 2` is below policy and above
        /// zero, so it gates — and a flag waives it.
        #[test]
        fn tier2_gates_a_below_policy_version_and_a_flag_waives_it() {
            let conn = setup_live(true);
            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", false)
                .expect_err("one copy against min_copies = 2 must gate");
            assert!(err.to_string().contains("refused"), "got: {err}");
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");

            let conn = setup_live(true);
            compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect("--yes waives Tier 2, which is the whole distinction");
            assert_eq!(status_of(&conn, "L6-SRC"), "retired");
        }

        /// No gate at all when the surviving coverage meets policy: the
        /// ordinary compaction must not become a ceremony.
        #[test]
        fn no_gate_at_all_when_every_version_stays_at_or_above_policy() {
            let conn = setup_live(true);
            let mut config = crate::config::Config::default();
            config.defaults.min_copies = 1;
            compact_finish(&conn, &config, "L6-SRC", false)
                .expect("one surviving copy meets a min_copies of 1");
            assert_eq!(status_of(&conn, "L6-SRC"), "retired");
        }

        /// Trap named in issue #147: the unprotected-live-slices refusal is
        /// a DIFFERENT fact and must survive intact. Here the slice has no
        /// copy anywhere AND the unit has another eligible volume, so only
        /// gate 1 can be what fires.
        #[test]
        fn the_unprotected_slice_refusal_is_still_absolute_and_still_first() {
            let conn = setup_live(true);
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           sha256_plain, encrypted_bytes, sha256_encrypted)
                 VALUES (1, 0, 1024, 'cafe', 1024, 'deadbeef')",
                [],
            )
            .unwrap();
            let slice_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position,
                                              sha256_on_volume, status)
                 VALUES (1, ?1, '5', 'deadbeef', 'written')",
                params![slice_id],
            )
            .unwrap();

            let err = compact_finish(&conn, &crate::config::Config::default(), "L6-SRC", true)
                .expect_err("an unprotected live slice is its own absolute refusal");
            assert!(
                err.to_string().contains("have no copy on another volume"),
                "gate 1 must still fire, and still first: {err}"
            );
            assert_eq!(status_of(&conn, "L6-SRC"), "sealed");
        }
    }

    // --- stream_verify_slice_to_staging (issue #86: read_slices/
    // compact_read streaming) -----------------------------------------------
    //
    // `stream_verify_slice_to_staging` is the per-slice logic shared by both
    // `read_slices` and `compact_read`, one call per slice — factored out
    // because both callers need it verbatim, not because it is the only
    // testable layer. `read_slices`/`compact_read` themselves now take
    // `&mut dyn Store` directly too (ADR-0006, C7): the CLI opens
    // `TapeStore::open_read` once and hands the store in, so the entry
    // points are the test surface — see the `read_slices_with_a_mem_store_...`
    // and `compact_read_with_a_mem_store_...` tests further down.
    // (`MemStore` is imported once, at the top of `mod tests`.)

    #[test]
    fn stream_verify_slice_to_staging_round_trips_and_trims_padding() {
        let mut store = MemStore::new(4096);
        let true_bytes = b"encrypted slice content, repeated a bit so on-tape block \
                           padding is real and not a no-op. "
            .repeat(20);
        let hash = direct_hash(&true_bytes);
        store
            .execute(
                &mut Cursor::new(true_bytes.clone()),
                true_bytes.len() as u64,
                false,
            )
            .unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("slice.dat");

        let outcome = stream_verify_slice_to_staging(
            &mut store,
            0,
            true_bytes.len() as u64,
            &[hash.as_str()],
            &dest,
        )
        .unwrap();
        assert!(matches!(outcome, SliceStreamOutcome::Verified));

        let on_disk = fs::read(&dest).unwrap();
        assert_eq!(
            on_disk, true_bytes,
            "staged file must hold exactly the true (unpadded) bytes, not the padded tail"
        );
    }

    /// A-1 (#613): a slice a recovery read stages is synced, with its
    /// directory entry, before it is called verified. `volume rewrite`
    /// erases its source once the staged slices verify; the page cache alone
    /// would hold the only copy until writeback.
    #[test]
    fn a_verified_staged_slice_is_synced_with_its_directory() {
        let mut store = MemStore::new(4096);
        let true_bytes = b"a slice a recovery read stages".repeat(10);
        let hash = direct_hash(&true_bytes);
        store
            .execute(
                &mut Cursor::new(true_bytes.clone()),
                true_bytes.len() as u64,
                false,
            )
            .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("slice.dat");
        crate::staging::durability::take();

        let outcome = stream_verify_slice_to_staging(
            &mut store,
            0,
            true_bytes.len() as u64,
            &[hash.as_str()],
            &dest,
        )
        .unwrap();
        assert!(matches!(outcome, SliceStreamOutcome::Verified));
        assert_eq!(
            crate::staging::durability::take(),
            vec![crate::staging::durability::Event::Synced(dest.clone())],
            "the staged slice and its directory were not synced before it was called verified"
        );
    }

    #[test]
    fn stream_verify_slice_to_staging_detects_mismatch_and_removes_the_partial_file() {
        let mut store = MemStore::new(4096);
        let true_bytes = b"some slice content that will not match the expected hash".to_vec();
        store
            .execute(
                &mut Cursor::new(true_bytes.clone()),
                true_bytes.len() as u64,
                false,
            )
            .unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("slice.dat");
        let wrong_hash = "0".repeat(64);

        let outcome = stream_verify_slice_to_staging(
            &mut store,
            0,
            true_bytes.len() as u64,
            &[wrong_hash.as_str()],
            &dest,
        )
        .unwrap();
        match outcome {
            SliceStreamOutcome::ChecksumMismatch { actual } => {
                assert_ne!(actual, wrong_hash);
                assert_eq!(actual, direct_hash(&true_bytes));
            }
            SliceStreamOutcome::Verified => panic!("must not verify against a wrong hash"),
        }
        assert!(
            !dest.exists(),
            "a corrupt/mismatched slice must not be left behind in staging \
             (streaming writes bytes before the hash is known, unlike the old \
             buffered check-then-write code, so this cleanup is load-bearing)"
        );
    }

    #[test]
    fn stream_verify_slice_to_staging_accepts_a_match_against_either_expected_hash() {
        // Mirrors read_slices'/compact_read's own `!= sha_on_vol &&
        // != sha_encrypted` either-match: the true hash is the SECOND
        // candidate here, proving a match anywhere in the list is accepted,
        // not just at index 0.
        let mut store = MemStore::new(4096);
        let true_bytes = b"content whose hash matches the second candidate only".to_vec();
        let hash = direct_hash(&true_bytes);
        store
            .execute(
                &mut Cursor::new(true_bytes.clone()),
                true_bytes.len() as u64,
                false,
            )
            .unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("slice.dat");
        let wrong = "0".repeat(64);

        let outcome = stream_verify_slice_to_staging(
            &mut store,
            0,
            true_bytes.len() as u64,
            &[wrong.as_str(), hash.as_str()],
            &dest,
        )
        .unwrap();
        assert!(matches!(outcome, SliceStreamOutcome::Verified));
    }

    #[test]
    fn stream_verify_slice_to_staging_cleans_up_on_a_tape_read_error() {
        // Nothing recorded at position 0 -> MemStore::read_file errors.
        // The destination file is created (empty) before the read is
        // attempted, so this proves the cleanup-on-error path removes it
        // rather than leaving an empty file behind.
        let mut store = MemStore::new(4096);
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("slice.dat");

        let err = stream_verify_slice_to_staging(&mut store, 0, 10, &["irrelevant"], &dest);
        assert!(err.is_err());
        assert!(
            !dest.exists(),
            "the empty file created before a failed read must not be left behind"
        );
    }

    #[test]
    fn read_slices_with_a_mem_store_stages_the_slice_and_updates_staging_path() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"read_slices MemStore fixture plaintext, repeated. ".repeat(10);
        let slice_id =
            seed_one_slice_fixture(&conn, "RSLABEL", "rs-unit", 4, &data, "completed", "staged");

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.staging.directory = tmp.path().to_string_lossy().into_owned();

        let mut store = mem_store_with_slice_at(4, &data);

        let report = read_slices(
            &conn,
            &config,
            "RSLABEL",
            "rs-unit",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap();
        assert_eq!(report.slices_read, 1);
        assert_eq!(report.bytes_read, data.len() as i64);

        let staging_path: String = conn
            .query_row(
                "SELECT staging_path FROM stage_slices WHERE id = ?1",
                params![slice_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!staging_path.is_empty());
        let on_disk = fs::read(&staging_path).unwrap();
        assert_eq!(on_disk, data, "staged bytes must be the true plaintext");
    }

    /// ADR-0012 2026-10-06 item 4: the directory `read-slices` copies a
    /// unit's slices into is named by the unit's uuid, not its name — the
    /// staging device holds no unit names (a directory name is plaintext
    /// on it).
    #[test]
    fn read_slices_names_its_directory_by_unit_uuid_not_name() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"read_slices directory-name fixture, repeated. ".repeat(10);
        let slice_id = seed_one_slice_fixture(
            &conn,
            "RSUUID",
            "secret-name",
            4,
            &data,
            "completed",
            "staged",
        );
        let uuid = "0123456789abcdef0123456789abcdef";
        conn.execute(
            "UPDATE units SET uuid = ?1 WHERE name = 'secret-name'",
            params![uuid],
        )
        .unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.staging.directory = tmp.path().to_string_lossy().into_owned();
        let mut store = mem_store_with_slice_at(4, &data);
        read_slices(
            &conn,
            &config,
            "RSUUID",
            "secret-name",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap();

        let staging_path: String = conn
            .query_row(
                "SELECT staging_path FROM stage_slices WHERE id = ?1",
                params![slice_id],
                |r| r.get(0),
            )
            .unwrap();
        let dir = Path::new(&staging_path).parent().unwrap();
        assert_eq!(dir, tmp.path().join(format!("clone-RSUUID-{uuid}")));
        assert!(
            !staging_path.contains("secret-name"),
            "no unit name under staging: {staging_path}"
        );
    }

    /// Issue #404: a signal stops `read-slices` between slices with a
    /// message naming how far it got and the command to run again — before
    /// this it read every slice regardless.
    #[test]
    fn read_slices_stops_between_slices_on_a_signal() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"read_slices interrupt fixture. ".repeat(10);
        let slice_id =
            seed_one_slice_fixture(&conn, "RSSTOP", "rs-stop", 4, &data, "completed", "staged");
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.staging.directory = tmp.path().to_string_lossy().into_owned();
        let mut store = mem_store_with_slice_at(4, &data);

        crate::signal::interrupt_this_thread(true);
        let r = read_slices(
            &conn,
            &config,
            "RSSTOP",
            "rs-stop",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        );
        crate::signal::interrupt_this_thread(false);
        let err = r.unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, TapectlError::Interrupted(_)), "{msg}");
        assert!(msg.contains("after 0 of 1 slices"), "{msg}");
        assert!(
            msg.contains("tapectl volume read-slices rs-stop --from RSSTOP"),
            "{msg}"
        );
        let (path, status): (Option<String>, String) = conn
            .query_row(
                "SELECT sl.staging_path, ss.status FROM stage_slices sl
                 JOIN stage_sets ss ON ss.id = sl.stage_set_id WHERE sl.id = ?1",
                params![slice_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(path, None, "no slice was read");
        assert_eq!(status, "cleaned", "nothing was promoted for writing");
    }

    #[test]
    fn compact_read_with_a_mem_store_stages_live_slices() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"compact_read MemStore fixture plaintext, repeated. ".repeat(10);
        seed_one_slice_fixture(&conn, "CRLABEL", "cr-unit", 4, &data, "completed", "staged");

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.staging.directory = tmp.path().to_string_lossy().into_owned();

        let mut store = mem_store_with_slice_at(4, &data);

        let report = compact_read(
            &conn,
            &config,
            "CRLABEL",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap();
        assert_eq!(report.slices_read, 1);
        assert_eq!(report.slices_skipped, 0);
        assert_eq!(report.bytes_read, data.len() as i64);
    }

    // ── issue #474: recovery reads ──

    /// A store with each `(position, bytes)` file at its position and a
    /// one-byte filler in every position before the last.
    fn mem_store_with_slices(slices: &[(u32, &[u8])]) -> MemStore {
        let last = slices.iter().map(|(p, _)| *p).max().unwrap();
        let mut store = MemStore::new(4096);
        for p in 0..=last {
            let bytes = slices
                .iter()
                .find(|(q, _)| *q == p)
                .map(|(_, b)| b.to_vec())
                .unwrap_or_else(|| filler_at(p));
            store
                .execute(&mut Cursor::new(bytes.clone()), bytes.len() as u64, false)
                .unwrap();
        }
        store
    }

    fn stage_set_of_slice(conn: &Connection, slice_id: i64) -> i64 {
        conn.query_row(
            "SELECT stage_set_id FROM stage_slices WHERE id = ?1",
            params![slice_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A further slice (number `number`) of the stage set
    /// `seed_one_slice_fixture` made, written at `position` of volume
    /// `label` and recorded with the hash of `claimed`.
    fn add_slice_to_set(
        conn: &Connection,
        stage_set_id: i64,
        label: &str,
        number: i64,
        position: u32,
        claimed: &[u8],
    ) -> i64 {
        let hash = direct_hash(claimed);
        conn.execute(
            "INSERT INTO stage_slices
                (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, ?2, ?3, ?3, ?4, ?4)",
            params![stage_set_id, number, claimed.len() as i64, hash],
        )
        .unwrap();
        let slice_id = conn.last_insert_rowid();
        let write_id: i64 = conn
            .query_row(
                "SELECT w.id FROM writes w JOIN volumes v ON v.id = w.volume_id
                 WHERE w.stage_set_id = ?1 AND v.label = ?2",
                params![stage_set_id, label],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status, sha256_on_volume)
             VALUES (?1, ?2, ?3, 'written', ?4)",
            params![write_id, slice_id, position.to_string(), hash],
        )
        .unwrap();
        slice_id
    }

    /// A further VERSION of `unit_name` (a one-slice, `cleaned` stage set)
    /// written to volume `label` at `position`. Returns the slice id.
    fn add_version(
        conn: &Connection,
        unit_name: &str,
        version: i64,
        snapshot_status: &str,
        label: &str,
        position: u32,
        bytes: &[u8],
    ) -> i64 {
        let unit_id: i64 = conn
            .query_row(
                "SELECT id FROM units WHERE name = ?1",
                params![unit_name],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
             VALUES (?1, ?2, ?3, '/tmp', 1, ?4)",
            params![unit_id, version, snapshot_status, bytes.len() as i64],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'cleaned', 524288)",
            params![snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();
        let hash = direct_hash(bytes);
        conn.execute(
            "INSERT INTO stage_slices
                (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, 1, ?2, ?2, ?3, ?3)",
            params![ss_id, bytes.len() as i64, hash],
        )
        .unwrap();
        let slice_id = conn.last_insert_rowid();
        let volume_id: i64 = conn
            .query_row(
                "SELECT id FROM volumes WHERE label = ?1",
                params![label],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![ss_id, snap_id, volume_id],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status, sha256_on_volume)
             VALUES (?1, ?2, ?3, 'written', ?4)",
            params![write_id, slice_id, position.to_string(), hash],
        )
        .unwrap();
        slice_id
    }

    /// A second, sealed volume `label` holding a completed write of
    /// `stage_set_id` — another copy of the same version.
    fn add_sealed_copy(conn: &Connection, stage_set_id: i64, label: &str) {
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
            params![label],
        )
        .unwrap();
        let volume_id = conn.last_insert_rowid();
        let snapshot_id: i64 = conn
            .query_row(
                "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                params![stage_set_id],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snapshot_id, volume_id],
        )
        .unwrap();
    }

    fn slice_staging_path(conn: &Connection, slice_id: i64) -> Option<String> {
        conn.query_row(
            "SELECT staging_path FROM stage_slices WHERE id = ?1",
            params![slice_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn stage_set_status(conn: &Connection, stage_set_id: i64) -> String {
        conn.query_row(
            "SELECT status FROM stage_sets WHERE id = ?1",
            params![stage_set_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn staging_config(dir: &Path) -> Config {
        let mut config = Config::default();
        config.staging.directory = dir.to_string_lossy().into_owned();
        config
    }

    /// A released (`cleaned`) one-unit, two-slice stage set on volume
    /// `label`, whose second slice reads back from the tape as `rotted`
    /// rather than the bytes it was recorded with. Returns
    /// `(good slice id, bad slice id, stage set id, tape)`.
    fn cleaned_set_with_a_rotted_second_slice(
        conn: &Connection,
        label: &str,
        unit: &str,
    ) -> (i64, i64, i64, MemStore) {
        let good = b"the first slice reads back whole. ".repeat(8);
        let second = b"the second slice, as it was written. ".repeat(8);
        let rotted = b"the second slice, as the tape gives it back!! ".repeat(8);
        let first_id = seed_one_slice_fixture(conn, label, unit, 4, &good, "completed", "current");
        let set_id = stage_set_of_slice(conn, first_id);
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let second_id = add_slice_to_set(conn, set_id, label, 2, 5, &second);
        (
            first_id,
            second_id,
            set_id,
            mem_store_with_slices(&[(4, &good), (5, &rotted)]),
        )
    }

    /// Issue #474 item 1: a `compact-read` that skips a slice does not stage
    /// the set it belonged to. Before, the set was promoted from its good
    /// slices, `volume write` then refused it (the skipped slice has no
    /// staged file, #402), and the remedy it named was a read from the very
    /// volume that had just failed.
    #[test]
    fn compact_read_with_one_bad_slice_leaves_the_set_cleaned_and_names_a_remedy_that_can_work() {
        let conn = crate::db::open_memory().unwrap();
        let (good_id, bad_id, set_id, mut store) =
            cleaned_set_with_a_rotted_second_slice(&conn, "CRBAD", "cr-bad");
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());

        let err = compact_read(
            &conn,
            &config,
            "CRBAD",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("1 slice(s) skipped due to checksum mismatch"),
            "{err}"
        );
        assert_eq!(
            stage_set_status(&conn, set_id),
            "cleaned",
            "a set with a skipped slice is not staged"
        );
        assert_eq!(slice_staging_path(&conn, good_id), None, "{err}");
        assert_eq!(slice_staging_path(&conn, bad_id), None);
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "what was read for the set was removed, directory and all"
        );
        // The only copy is the volume that just failed: not named. The
        // remedy is to stage the version again, which works for an active
        // unit.
        assert!(
            !err.contains("--from CRBAD"),
            "the remedy must not send the operator back to the failing volume: {err}"
        );
        assert!(
            err.contains("tapectl stage clean --unit cr-bad --version 1 --force")
                && err.contains("tapectl stage create cr-bad --version 1"),
            "{err}"
        );
    }

    /// The remedy names ANOTHER sealed copy when there is one, with the
    /// version it is for.
    #[test]
    fn compact_read_remedy_names_another_copy_never_the_failing_volume() {
        let conn = crate::db::open_memory().unwrap();
        let (_, _, set_id, mut store) =
            cleaned_set_with_a_rotted_second_slice(&conn, "CRBAD2", "cr-bad2");
        add_sealed_copy(&conn, set_id, "CRGOOD2");
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());

        let err = compact_read(
            &conn,
            &config,
            "CRBAD2",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("tapectl volume read-slices cr-bad2 --from CRGOOD2 --version 1"),
            "{err}"
        );
        assert!(!err.contains("--from CRBAD2"), "{err}");
    }

    /// The coverage query's exclusion on its own: the newest copy is the
    /// one excluded, so the older one answers; excluding the only copy
    /// answers nothing.
    #[test]
    fn in_service_copy_of_version_excluding_skips_the_named_volume() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"coverage exclusion fixture. ".repeat(4);
        let slice_id = seed_one_slice_fixture(
            &conn,
            "COV-OLD",
            "cov-unit",
            4,
            &data,
            "completed",
            "current",
        );
        let set_id = stage_set_of_slice(&conn, slice_id);
        add_sealed_copy(&conn, set_id, "COV-NEW");
        let (unit_id, old_id, new_id): (i64, i64, i64) = (
            conn.query_row("SELECT id FROM units WHERE name = 'cov-unit'", [], |r| {
                r.get(0)
            })
            .unwrap(),
            conn.query_row("SELECT id FROM volumes WHERE label = 'COV-OLD'", [], |r| {
                r.get(0)
            })
            .unwrap(),
            conn.query_row("SELECT id FROM volumes WHERE label = 'COV-NEW'", [], |r| {
                r.get(0)
            })
            .unwrap(),
        );
        let ask = |exclude| {
            coverage::in_service_copy_of_version_excluding(&conn, unit_id, 1, exclude).unwrap()
        };
        assert_eq!(ask(None).as_deref(), Some("COV-NEW"), "newest first");
        assert_eq!(
            coverage::in_service_copy_of_version(&conn, unit_id, 1)
                .unwrap()
                .as_deref(),
            Some("COV-NEW")
        );
        assert_eq!(ask(Some(new_id)).as_deref(), Some("COV-OLD"));
        conn.execute(
            "UPDATE volumes SET status = 'retired' WHERE id = ?1",
            params![old_id],
        )
        .unwrap();
        assert_eq!(ask(Some(new_id)), None, "nothing else is in service");
    }

    /// A fully read set IS staged (the promotion this change narrows,
    /// pinned so narrowing it cannot turn into never doing it).
    #[test]
    fn compact_read_stages_a_released_set_it_read_in_full() {
        let conn = crate::db::open_memory().unwrap();
        let first = b"compact-read in full, slice one. ".repeat(8);
        let second = b"compact-read in full, slice two. ".repeat(8);
        let first_id =
            seed_one_slice_fixture(&conn, "CROK", "cr-ok", 4, &first, "completed", "current");
        let set_id = stage_set_of_slice(&conn, first_id);
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let second_id = add_slice_to_set(&conn, set_id, "CROK", 2, 5, &second);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let mut store = mem_store_with_slices(&[(4, &first), (5, &second)]);

        let report = compact_read(
            &conn,
            &config,
            "CROK",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap();

        assert_eq!(report.slices_read, 2);
        assert_eq!(stage_set_status(&conn, set_id), "staged");
        for id in [first_id, second_id] {
            let path = slice_staging_path(&conn, id).expect("a staged path");
            assert!(Path::new(&path).is_file(), "{path}");
        }
        assert!(
            staging::staged_slice_problems(&conn, set_id)
                .unwrap()
                .listed()
                .is_empty(),
            "the staged set is whole on disk"
        );
    }

    /// Issue #474 item 2: `--version` reads one version; by default the
    /// reclaimable and purged ones are left alone, as `compact-read` does.
    #[test]
    fn read_slices_reads_the_named_version_and_by_default_skips_reclaimable_and_purged() {
        let conn = crate::db::open_memory().unwrap();
        let v1 = b"version one's ciphertext. ".repeat(6);
        let v2 = b"version two's ciphertext. ".repeat(6);
        let v3 = b"version three's ciphertext. ".repeat(6);
        seed_one_slice_fixture(&conn, "RSV", "rs-v", 4, &v1, "completed", "current");
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let v2_slice = add_version(&conn, "rs-v", 2, "reclaimable", "RSV", 5, &v2);
        let v3_slice = add_version(&conn, "rs-v", 3, "purged", "RSV", 6, &v3);
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let read = |version: Option<i64>| {
            let mut store = mem_store_with_slices(&[(4, &v1), (5, &v2), (6, &v3)]);
            read_slices(
                &conn,
                &config,
                "RSV",
                "rs-v",
                version,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
        };

        // Default: version 1 only.
        let report = read(None).unwrap();
        assert_eq!(report.versions, vec![1]);
        assert_eq!(report.slices_read, 1);
        assert_eq!(slice_staging_path(&conn, v2_slice), None);
        assert_eq!(slice_staging_path(&conn, v3_slice), None);

        // Named: that version, whatever its state.
        let report = read(Some(2)).unwrap();
        assert_eq!(report.versions, vec![2]);
        assert_eq!(report.slices_read, 1);
        assert!(slice_staging_path(&conn, v2_slice).is_some());
        assert_eq!(slice_staging_path(&conn, v3_slice), None);

        // A version the volume does not hold.
        let err = read(Some(9)).unwrap_err().to_string();
        assert!(err.contains("version 9"), "{err}");
    }

    /// With every version reclaimable the unit is on the volume and the
    /// default hides it: the refusal says so rather than "no slices".
    #[test]
    fn read_slices_says_when_the_default_hid_every_version() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"every version reclaimable. ".repeat(6);
        seed_one_slice_fixture(
            &conn,
            "RSALL",
            "rs-all",
            4,
            &data,
            "completed",
            "reclaimable",
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let mut store = mem_store_with_slice_at(4, &data);

        let err = read_slices(
            &conn,
            &config,
            "RSALL",
            "rs-all",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("reclaimable or purged"), "{err}");
        assert!(err.contains("--version"), "{err}");
    }

    /// Issue #474 item 2: the staging directory is checked before the first
    /// slice is read. The need is exact, so it is a refusal naming both
    /// figures, and the tape is not touched.
    #[test]
    fn read_slices_refuses_before_reading_when_staging_cannot_hold_the_slices() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"a slice staging has no room for. ".repeat(10);
        let slice_id =
            seed_one_slice_fixture(&conn, "RSFULL", "rs-full", 4, &data, "completed", "staged");
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let mut store = mem_store_with_slice_at(4, &data);
        let _free = staging::FreeSpaceOverride::set(data.len() as u64 - 1);

        let err = read_slices(
            &conn,
            &config,
            "RSFULL",
            "rs-full",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("refusing to read"), "{err}");
        assert!(err.contains("free") && err.contains("need"), "{err}");
        assert_eq!(slice_staging_path(&conn, slice_id), None);
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "no directory was made for a read that never started"
        );
        // Room for exactly the bytes: reads.
        drop(_free);
        let _free = staging::FreeSpaceOverride::set(data.len() as u64);
        read_slices(
            &conn,
            &config,
            "RSFULL",
            "rs-full",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap();
    }

    /// R9 (review round 1, ADR-0012 item 347 Q14): a catalog position that
    /// is not a file number is refused by name before any slice is read
    /// (File 0's corroboration has read the tape's identity by then),
    /// never read as file 0 (the ID thunk) and reported as a checksum
    /// mismatch at position 0.
    #[test]
    fn read_slices_refuses_a_catalog_position_that_is_not_a_file_number() {
        struct Counting {
            inner: MemStore,
            reads: Vec<u32>,
        }
        impl Store for Counting {
            crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
            fn read_file(&mut self, position: u32, sink: &mut dyn std::io::Write) -> Result<u64> {
                self.reads.push(position);
                self.inner.read_file(position, sink)
            }
        }
        let conn = crate::db::open_memory().unwrap();
        let data = b"a slice whose catalog position is damaged. ".repeat(10);
        let slice_id =
            seed_one_slice_fixture(&conn, "RSPOS", "rs-pos", 4, &data, "completed", "staged");
        conn.execute("UPDATE write_positions SET position = '12a'", [])
            .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let mut store = Counting {
            inner: mem_store_with_slice_at(4, &data),
            reads: Vec::new(),
        };
        let err = read_slices(
            &conn,
            &config,
            "RSPOS",
            "rs-pos",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("\"12a\""), "{err}");
        assert!(err.contains("not a file number"), "{err}");
        // File 0 is read once, to corroborate the tape before the catalog's
        // slices are looked up (#193); no slice is read.
        assert_eq!(store.reads, [0], "a slice was read: {:?}", store.reads);
        assert_eq!(slice_staging_path(&conn, slice_id), None);
    }

    /// SIMPLIFY-1 (ADR-0012 item 339, RV-6): `volume compact-read`, and
    /// `volume compact`'s step 1 through the same function, check the
    /// staging directory before the first slice is read, with the check
    /// `read-slices` makes (#474): a refusal naming both figures, the tape
    /// not read and nothing staged.
    #[test]
    fn compact_read_refuses_before_reading_when_staging_cannot_hold_the_slices() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"a live slice staging has no room for. ".repeat(10);
        let slice_id =
            seed_one_slice_fixture(&conn, "CRFULL", "cr-full", 4, &data, "completed", "current");
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());
        let mut store = mem_store_with_slice_at(4, &data);
        let _free = staging::FreeSpaceOverride::set(data.len() as u64 - 1);

        let err = compact_read(
            &conn,
            &config,
            "CRFULL",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("refusing to read the live slices of \"CRFULL\" into staging"),
            "{err}"
        );
        assert!(err.contains("free") && err.contains("need"), "{err}");
        assert_eq!(slice_staging_path(&conn, slice_id), None);
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "no directory was made for a read that never started"
        );
        // Room for exactly the bytes: reads.
        drop(_free);
        let _free = staging::FreeSpaceOverride::set(data.len() as u64);
        let report = compact_read(
            &conn,
            &config,
            "CRFULL",
            &mut store,
            site(Operation::VolumeCompactRead),
        )
        .unwrap();
        assert_eq!(report.slices_read, 1);
    }

    /// Issue #474 item 3: a `read-slices` that fails partway leaves nothing
    /// behind — the slice it had already read is unlinked, its
    /// `staging_path` is back to what it was, the set is not promoted and
    /// the directory it made is gone.
    #[test]
    fn a_failed_read_slices_leaves_nothing_behind() {
        let conn = crate::db::open_memory().unwrap();
        let (good_id, bad_id, set_id, mut store) =
            cleaned_set_with_a_rotted_second_slice(&conn, "RSFAIL", "rs-fail");
        // The first slice already had a path recorded (a legitimate file in
        // the original staging directory of some earlier life of the set).
        conn.execute(
            "UPDATE stage_slices SET staging_path = '/original/staging/first.age' WHERE id = ?1",
            params![good_id],
        )
        .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());

        let err = read_slices(
            &conn,
            &config,
            "RSFAIL",
            "rs-fail",
            None,
            &mut store,
            site(Operation::VolumeReadSlices),
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("checksum mismatch reading slice at position 5"),
            "{err}"
        );
        assert_eq!(
            slice_staging_path(&conn, good_id).as_deref(),
            Some("/original/staging/first.age"),
            "a path that was there before the read is put back"
        );
        assert_eq!(slice_staging_path(&conn, bad_id), None);
        assert_eq!(stage_set_status(&conn, set_id), "cleaned");
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "the slice read before the failure and its directory are gone"
        );
    }

    /// The same, for the interrupt that arrives between slices.
    #[test]
    fn an_interrupted_read_slices_leaves_nothing_behind_either() {
        let conn = crate::db::open_memory().unwrap();
        let (good_id, _bad_id, set_id, mut store) =
            cleaned_set_with_a_rotted_second_slice(&conn, "RSINT", "rs-int");
        let tmp = tempfile::TempDir::new().unwrap();
        let config = staging_config(tmp.path());

        crate::signal::interrupt_this_thread(true);
        let r = read_slices(
            &conn,
            &config,
            "RSINT",
            "rs-int",
            Some(1),
            &mut store,
            site(Operation::VolumeReadSlices),
        );
        crate::signal::interrupt_this_thread(false);
        let msg = r.unwrap_err().to_string();

        assert!(
            msg.contains("--version 1"),
            "the re-run names the version: {msg}"
        );
        assert_eq!(slice_staging_path(&conn, good_id), None);
        assert_eq!(stage_set_status(&conn, set_id), "cleaned");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// Issue #483: `compact-read` reports the stage sets it promoted and the
    /// slice files it wrote, with the `staging_path` each replaced — what
    /// `volume rewrite` re-reads from the disk and puts back if it refuses.
    #[test]
    fn compact_read_reports_the_sets_and_files_it_staged() {
        let conn = crate::db::open_memory().unwrap();
        let data = b"compact_read report fixture plaintext, repeated. ".repeat(10);
        let slice_id = seed_one_slice_fixture(
            &conn,
            "CRREPORT",
            "cr-report",
            4,
            &data,
            "completed",
            "staged",
        );
        let set_id = stage_set_of_slice(&conn, slice_id);
        conn.execute("UPDATE stage_sets SET status = 'cleaned'", [])
            .unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.staging.directory = tmp.path().to_string_lossy().into_owned();
        let mut store = mem_store_with_slice_at(4, &data);
        let report = compact_read(
            &conn,
            &config,
            "CRREPORT",
            &mut store,
            site(Operation::VolumeRewrite),
        )
        .unwrap();

        assert_eq!(report.staged_sets, vec![set_id]);
        assert_eq!(report.staged.len(), 1);
        let staged = &report.staged[0];
        assert_eq!(staged.slice_id, slice_id);
        assert_eq!(staged.stage_set_id, set_id);
        assert_eq!(staged.prior, None, "the set was released: no path before");
        assert_eq!(std::fs::read(&staged.path).unwrap(), data);
        assert!(staged.path.starts_with(tmp.path().join("compact-CRREPORT")));
        let (path, status): (Option<String>, String) = conn
            .query_row(
                "SELECT sl.staging_path, ss.status FROM stage_slices sl
                 JOIN stage_sets ss ON ss.id = sl.stage_set_id WHERE sl.id = ?1",
                params![slice_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(path.as_deref(), Some(staged.path.to_str().unwrap()));
        assert_eq!(status, "staged");
    }

    /// #478 (`layout-session.md` "Per-slice release"): a recovery read that
    /// stages a released slice again clears its `released_at`, and a read
    /// that does not finish puts both columns back as it found them.
    #[test]
    fn a_recovery_read_restaging_a_released_slice_clears_released_at_and_undo_restores_it() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active');
             INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 SELECT 'b', 'b', id, 'mtime_size', 1, 'active' FROM tenants;
             INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 SELECT id, 1, 'staged', '/tmp', 1, 10 FROM units;
             INSERT INTO stage_sets (snapshot_id, status, slice_size)
                 SELECT id, 'staged', 524288 FROM snapshots;
             INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes, encrypted_bytes,
                                       sha256_plain, sha256_encrypted, staging_path, released_at)
                 SELECT id, 1, 10, 10, 'a', 'b', NULL, '2026-10-23 00:00:00' FROM stage_sets;",
        )
        .unwrap();
        let (slice_id, set_id): (i64, i64) = conn
            .query_row("SELECT id, stage_set_id FROM stage_slices", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let row = || -> (Option<String>, Option<String>) {
            conn.query_row(
                "SELECT staging_path, released_at FROM stage_slices WHERE id = ?1",
                params![slice_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("b_1.age");
        fs::write(&path, b"ciphertext").unwrap();

        let mut run = StagedRun::default();
        run.record(&conn, slice_id, set_id, &path).unwrap();
        assert_eq!(row(), (Some(path.to_string_lossy().into_owned()), None));

        run.undo(&conn, None);
        assert_eq!(row(), (None, Some("2026-10-23 00:00:00".to_string())));
        assert!(!path.exists(), "the failed read's file is removed");
    }

    /// T5.3 (ADR-0012 item 288 over item 133): `compact-read` carries a
    /// volume that holds a range.
    mod compaction_of_a_range {
        use super::*;
        use crate::tape::fake::Op;

        /// [`loaded_fixture`] with `lv-unit`'s write a range: the tape ended
        /// in it, its slice 1 at file 4 written.
        fn range_fixture(label: &str) -> (Connection, i64, crate::tape::fake::FakeTape) {
            let (conn, volume_id, fake) = loaded_fixture(label);
            conn.execute("UPDATE writes SET status = 'range'", [])
                .unwrap();
            (conn, volume_id, fake)
        }

        /// T5.3 (ADR-0012 item 288 over item 133): `compact-read` of a volume
        /// holding only a range reads the slices the volume holds, stages
        /// them, and promotes the set to `staged`: what must have been read
        /// is what the volume holds of it, not every slice of the set.
        #[test]
        fn compact_read_of_a_volume_holding_a_range_stages_the_slices_it_holds() {
            let (conn, _volume_id, fake) = range_fixture("RG-CR");
            // The set has a second slice no volume in this fixture holds.
            conn.execute(
                "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                           sha256_plain, encrypted_bytes, sha256_encrypted)
                 SELECT stage_set_id, 2, 10, 'p2', 10, 'e2' FROM stage_slices LIMIT 1",
                [],
            )
            .unwrap();
            let mut store = fake_store(&fake);
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            let report = compact_read(
                &conn,
                &config,
                "RG-CR",
                &mut store,
                site(Operation::VolumeCompactRead),
            )
            .expect("a range's slices are read");
            assert_eq!(report.slices_read, 1);
            assert!(fake.ops().contains(&Op::Read(4)), "{:?}", fake.ops());
            assert_eq!(report.staged_sets.len(), 1, "the set is promoted");
            let staged: Vec<Option<String>> = conn
                .prepare("SELECT staging_path FROM stage_slices ORDER BY slice_number")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(staged[0].is_some() && staged[1].is_none(), "{staged:?}");
        }
    }

    /// Issue #476 (ADR-0012 2026-10-06 item 15) for the recovery reader:
    /// `volume read-slices` and `volume compact-read` refuse a tape needing a
    /// feature this tapectl does not know, from File 0's one read, before
    /// any content file is read (the rule's verify half is in
    /// `volume::verify`'s tests).
    mod requires_fence {
        use super::*;
        use crate::tape::fake::Op;
        use crate::volume::test_support::requires_fence::*;
        use crate::volume::test_support::{contact_rows, fake_store};

        // ── volume read-slices ──

        #[test]
        fn read_slices_refuses_a_tape_requiring_an_unknown_feature_before_reading_a_slice() {
            let (conn, volume_id, fake) = fixture("RQ-RS", UNKNOWN);
            let mut store = fake_store(&fake);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = config_with_staging(tmp.path());

            let err = read_slices(
                &conn,
                &config,
                "RQ-RS",
                "lv-unit",
                None,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
            .unwrap_err()
            .to_string();
            assert_refusal(&err, &fake);
            assert_only_file0_was_read(&fake);
            let staged: Option<String> = conn
                .query_row("SELECT staging_path FROM stage_slices", [], |r| r.get(0))
                .unwrap();
            assert!(staged.is_none(), "nothing was staged: {staged:?}");
            assert_eq!(
                std::fs::read_dir(tmp.path()).unwrap().count(),
                0,
                "no staging directory was made"
            );
            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "{contacts:?}");
            assert_eq!(contacts[0].0, "volume read-slices");
            assert_eq!(contacts[0].1, Some(volume_id));
            assert_eq!(contacts[0].2.as_deref(), Some("failed"));
        }

        /// The positive control: a File 0 requiring only what this tapectl
        /// knows reads and stages the slice.
        #[test]
        fn read_slices_of_a_tape_requiring_nothing_stages_the_slice_as_before() {
            let (conn, _, fake) = fixture("RQ-RSOK", STATED);
            let mut store = fake_store(&fake);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = config_with_staging(tmp.path());
            let report = read_slices(
                &conn,
                &config,
                "RQ-RSOK",
                "lv-unit",
                None,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
            .unwrap();
            assert_eq!(report.slices_read, 1);
            assert!(
                fake.ops().contains(&Op::Read(4)),
                "the slice was read: {:?}",
                fake.ops()
            );
        }

        // ── volume compact-read ──

        #[test]
        fn compact_read_refuses_a_tape_requiring_an_unknown_feature_before_reading_a_slice() {
            let (conn, volume_id, fake) = fixture("RQ-CR", UNKNOWN);
            let mut store = fake_store(&fake);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = config_with_staging(tmp.path());

            let err = compact_read(
                &conn,
                &config,
                "RQ-CR",
                &mut store,
                site(Operation::VolumeCompactRead),
            )
            .unwrap_err()
            .to_string();
            assert_refusal(&err, &fake);
            assert_only_file0_was_read(&fake);
            let staged: Option<String> = conn
                .query_row("SELECT staging_path FROM stage_slices", [], |r| r.get(0))
                .unwrap();
            assert!(staged.is_none(), "nothing was staged: {staged:?}");
            assert_eq!(
                std::fs::read_dir(tmp.path()).unwrap().count(),
                0,
                "no compact directory was made"
            );
            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "{contacts:?}");
            assert_eq!(contacts[0].0, "volume compact-read");
            assert_eq!(contacts[0].1, Some(volume_id));
            assert_eq!(contacts[0].2.as_deref(), Some("failed"));
        }

        #[test]
        fn compact_read_of_a_tape_requiring_nothing_reads_the_slice_as_before() {
            let (conn, _, fake) = fixture("RQ-CROK", STATED);
            let mut store = fake_store(&fake);
            let tmp = tempfile::TempDir::new().unwrap();
            let config = config_with_staging(tmp.path());
            let report = compact_read(
                &conn,
                &config,
                "RQ-CROK",
                &mut store,
                site(Operation::VolumeCompactRead),
            )
            .unwrap();
            assert_eq!(report.slices_read, 1);
            assert!(
                fake.ops().contains(&Op::Read(4)),
                "the slice was read: {:?}",
                fake.ops()
            );
        }
    }

    /// Per-call-site contact tests of `volume read-slices` and
    /// `volume compact-read` (ADR-0012, issues #193/#164): each contact
    /// calls the corroboration rule and records one contact under the
    /// command its site carries. Moved from `volume::write`'s tests, where
    /// they shared its fixtures.
    mod contacts {
        use super::*;
        use crate::volume::test_support::{
            contact_count, mem_store_v2_tape, only_contact, volume_id, wrong_tape,
        };

        // ── the other store-injectable contacts ──

        #[test]
        fn read_slices_refuses_the_wrong_tape_before_reading_a_slice() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "RS-WANT", "RS-LOADED", "rs-unit2");
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            let err = read_slices(
                &conn,
                &config,
                "RS-WANT",
                "rs-unit2",
                None,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong tape"), "{err}");
            let staged: Option<String> = conn
                .query_row("SELECT staging_path FROM stage_slices", [], |r| r.get(0))
                .unwrap();
            assert!(
                staged.is_none(),
                "a refused contact must not have staged anything: {staged:?}"
            );
        }

        #[test]
        fn compact_read_refuses_the_wrong_tape_before_reading_a_slice() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "CR-WANT", "CR-LOADED", "cr-unit2");
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            let err = compact_read(
                &conn,
                &config,
                "CR-WANT",
                &mut store,
                site(Operation::VolumeCompactRead),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong tape"), "{err}");
        }

        // ── issue #296: the contact ROW each of these writes ──

        #[test]
        fn read_slices_records_one_contact_naming_the_command() {
            let conn = crate::db::open_memory().unwrap();
            let data = b"read-slices contact fixture bytes, repeated. ".repeat(4);
            seed_one_slice_fixture(&conn, "RSC-OK", "rsc-unit", 4, &data, "completed", "staged");
            let v = volume_id(&conn, "RSC-OK");
            let mut store = mem_store_v2_tape("RSC-OK", &data, &data);
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            read_slices(
                &conn,
                &config,
                "RSC-OK",
                "rsc-unit",
                None,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
            .unwrap();

            assert_eq!(contact_count(&conn), 1);
            let (operation, outcome, _) = only_contact(&conn);
            assert_eq!(operation, "volume read-slices");
            assert_eq!(outcome.as_deref(), Some("ok"));
            let vol: Option<i64> = conn
                .query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(vol, Some(v));
        }

        #[test]
        fn read_slices_refused_for_the_wrong_tape_still_records_its_contact() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "RSC-WANT", "RSC-LOADED", "rsc-w-unit");
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            read_slices(
                &conn,
                &config,
                "RSC-WANT",
                "rsc-w-unit",
                None,
                &mut store,
                site(Operation::VolumeReadSlices),
            )
            .unwrap_err();

            let (operation, outcome, _) = only_contact(&conn);
            assert_eq!(operation, "volume read-slices");
            assert_eq!(outcome.as_deref(), Some("failed"));
        }

        /// `volume compact-read` and `volume compact` share ONE function and
        /// differ only in the operation their site carries. Both halves are
        /// asserted, because a constant inside `compact_read` would pass the
        /// first and silently mislabel every step 1 of the interactive
        /// command.
        #[test]
        fn compact_read_records_the_operation_its_site_carries_not_a_constant() {
            for (operation, expected) in [
                (Operation::VolumeCompactRead, "volume compact-read"),
                (Operation::VolumeCompact, "volume compact"),
                // Issue #483: `volume rewrite`'s read is its own command.
                (Operation::VolumeRewrite, "volume rewrite"),
            ] {
                let conn = crate::db::open_memory().unwrap();
                let data = b"compact-read contact fixture bytes, repeated. ".repeat(4);
                seed_one_slice_fixture(
                    &conn,
                    "CRC-OK",
                    "crc-unit",
                    4,
                    &data,
                    "completed",
                    "current",
                );
                let mut store = mem_store_v2_tape("CRC-OK", &data, &data);
                let tmp = tempfile::TempDir::new().unwrap();
                let mut config = Config::default();
                config.staging.directory = tmp.path().to_string_lossy().into_owned();

                compact_read(&conn, &config, "CRC-OK", &mut store, site(operation)).unwrap();

                assert_eq!(contact_count(&conn), 1);
                let (recorded, outcome, _) = only_contact(&conn);
                assert_eq!(
                    recorded, expected,
                    "the operation must come from the SITE: `volume compact` step 1 and \
                     `volume compact-read` are different commands through one function"
                );
                assert_eq!(outcome.as_deref(), Some("ok"));
            }
        }

        /// Issue #650 D2 (ADR-0012 item 345): the phases a compact-read
        /// records go under the command its contact is, as the contact row
        /// does: `volume compact` and `volume rewrite` record theirs as
        /// themselves, not as "volume compact-read".
        #[test]
        fn compact_read_records_its_phases_under_the_command_its_site_carries() {
            for (operation, expected) in [
                (Operation::VolumeCompactRead, "volume compact-read"),
                (Operation::VolumeCompact, "volume compact"),
                (Operation::VolumeRewrite, "volume rewrite"),
            ] {
                let conn = crate::db::open_memory().unwrap();
                let data = b"compact-read phase label fixture, repeated. ".repeat(4);
                seed_one_slice_fixture(
                    &conn,
                    "CRP-OK",
                    "crp-unit",
                    4,
                    &data,
                    "completed",
                    "current",
                );
                let v = volume_id(&conn, "CRP-OK");
                let mut store = mem_store_v2_tape("CRP-OK", &data, &data);
                let tmp = tempfile::TempDir::new().unwrap();
                let mut config = Config::default();
                config.staging.directory = tmp.path().to_string_lossy().into_owned();
                let _capture = crate::progress::start_capture();

                compact_read(&conn, &config, "CRP-OK", &mut store, site(operation)).unwrap();

                let labels: std::collections::BTreeSet<String> =
                    crate::db::phase_timings::latest_for_volume(&conn, v)
                        .unwrap()
                        .into_iter()
                        .map(|p| p.operation)
                        .collect();
                assert_eq!(
                    labels,
                    std::collections::BTreeSet::from([expected.to_string()]),
                    "{operation:?}: the phases are recorded, under the contact's own command"
                );
            }
        }

        #[test]
        fn compact_read_refused_for_the_wrong_tape_still_records_its_contact() {
            let conn = crate::db::open_memory().unwrap();
            let mut store = wrong_tape(&conn, "CRC-WANT", "CRC-LOADED", "crc-w-unit");
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = Config::default();
            config.staging.directory = tmp.path().to_string_lossy().into_owned();

            compact_read(
                &conn,
                &config,
                "CRC-WANT",
                &mut store,
                site(Operation::VolumeCompactRead),
            )
            .unwrap_err();

            let (operation, outcome, _) = only_contact(&conn);
            assert_eq!(operation, "volume compact-read");
            assert_eq!(outcome.as_deref(), Some("failed"));
        }

        /// Issue #650 D3 (ADR-0012 item 345): a read-slices or compact-read
        /// whose label the catalog does not know has no volume to record its
        /// phases against, so it drains them (left in the session log only),
        /// as verify, raw-volume and the loaded-restore refusal drain theirs.
        /// Left on the thread, a later command in the same process would
        /// record them under its own label.
        #[test]
        fn a_read_whose_volume_does_not_resolve_drains_its_phases() {
            for operation in [Operation::VolumeReadSlices, Operation::VolumeCompactRead] {
                let conn = crate::db::open_memory().unwrap();
                let data = b"phases of a read with no volume, repeated. ".repeat(4);
                let mut store = mem_store_v2_tape("D3-UNKNOWN", &data, &data);
                let tmp = tempfile::TempDir::new().unwrap();
                let mut config = Config::default();
                config.staging.directory = tmp.path().to_string_lossy().into_owned();
                let _capture = crate::progress::start_capture();

                let err = match operation {
                    Operation::VolumeReadSlices => read_slices(
                        &conn,
                        &config,
                        "D3-UNKNOWN",
                        "d3-unit",
                        None,
                        &mut store,
                        site(operation),
                    )
                    .map(|_| ()),
                    _ => compact_read(&conn, &config, "D3-UNKNOWN", &mut store, site(operation))
                        .map(|_| ()),
                }
                .unwrap_err();

                assert!(
                    matches!(err, TapectlError::VolumeNotFound(_)),
                    "{operation:?}: {err}"
                );
                assert_eq!(contact_count(&conn), 1, "positive control: a contact");
                let left: Vec<String> = crate::progress::drain()
                    .into_iter()
                    .map(|p| p.phase)
                    .collect();
                assert!(
                    left.is_empty(),
                    "{operation:?}: phases left for a later command to record: {left:?}"
                );
            }
        }
    }
}
