//! The source against its snapshot (issue #32/H6, #364): by metadata
//! before anything is staged ([`plan`]), and by content once tar has run
//! ([`judge_against_baselines`]). `stage create` takes each file's sha256
//! from the tar stream as it passes (ADR-0012 item 253) and compares it
//! with the baselines [`plan`] gathers.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rusqlite::{params, Connection};

use crate::db::files::FileKind;
use crate::error::{Result, TapectlError};
use crate::util::HashingReader;
use crate::volume::filetable::Row;
use crate::volume::index::on_disk;

/// One regular file of the snapshot, as the source walk found it.
#[derive(Debug, Clone)]
pub(crate) struct PlannedFile {
    /// In the escaped form (§1.5); [`on_disk`] gives the name's bytes.
    rel_path: String,
    expected_size: i64,
    /// `files.sha256` from an earlier stage of this snapshot, if any.
    baseline: Option<String>,
    /// Whether the file's mtime moved since the snapshot recorded it, read
    /// at whole seconds as the walk records it (review 15 B6-4, as `unit
    /// check-integrity` judges, ADR-0012 items 208 and 224). `false` where
    /// the version recorded no mtime: an edit cannot be told from damage.
    mtime_moved: bool,
}

/// The regular files tar reads, checked against the snapshot by metadata
/// alone ([`plan`]).
#[derive(Debug)]
pub(crate) struct SourcePlan {
    files: Vec<PlannedFile>,
}

impl SourcePlan {
    /// Each regular file's recorded sha256 (hex), where the version has one:
    /// what a stream hash is compared with (`volume-format-v3.md` §3.2).
    pub(crate) fn baselines(&self) -> HashMap<&str, &str> {
        self.files
            .iter()
            .filter_map(|f| f.baseline.as_deref().map(|b| (f.rel_path.as_str(), b)))
            .collect()
    }

    /// The planned files whose mtime moved since the snapshot.
    fn moved(&self) -> HashSet<&str> {
        self.files
            .iter()
            .filter(|f| f.mtime_moved)
            .map(|f| f.rel_path.as_str())
            .collect()
    }

    /// The bytes tar will read of the planned files.
    pub(crate) fn total_bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|f| f.expected_size.max(0) as u64)
            .sum()
    }
}

/// Check the source against the snapshot's file list by metadata alone
/// (issue #364). This is what refuses before tar starts: a manifest file
/// gone from disk (MISSING), at another size (DIRTY), with a moved mtime on
/// a version never staged (DIRTY; review 16 WP-12), or excluded since the
/// snapshot (issue #464). Content (BITROT, and a file changing while
/// staging reads it) is checked as the stream passes and after tar.
///
/// A manifest file the patterns exclude since the snapshot is refused
/// (issue #464): the snapshot no longer describes the unit as it is staged,
/// and `snapshot create` is the remedy.
///
/// Also diffs the on-disk file set against the manifest for NEW files (issue
/// #32/H6): a file the catalog has never seen is a warning, not a refusal.
/// tar is given the snapshot's own list (`volume-format-v3.md` §3.1), so a
/// NEW file is not archived until a snapshot records it.
///
/// `global_excludes` is `config.defaults.global_excludes` (issue #49) —
/// passed through to `walk_directory`, so a globally-excluded file appearing
/// after `snapshot create` is not falsely reported NEW.
pub(crate) fn plan(
    conn: &Connection,
    snapshot_id: i64,
    source_path: &str,
    global_excludes: &[String],
) -> Result<SourcePlan> {
    let base = Path::new(source_path);

    // Every non-directory entry of the manifest, with any established sha256
    // baseline and its recorded file_type (issue #33/H7: 'regular' /
    // 'symlink' / 'special'). NEW detection needs every non-directory path,
    // symlink/special included, or a staged symlink would reappear as NEW
    // on every re-stage.
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, fv.sha256, fv.kind, fv.mtime_ns FROM {}
         WHERE fv.snapshot_id = ?1 AND fv.kind <> 0
         ORDER BY fv.path_id",
        crate::db::files::VERSION_FILES
    ))?;
    // (path, size, baseline, kind, recorded mtime)
    #[allow(clippy::type_complexity)]
    let all_entries: Vec<(String, i64, Option<String>, FileKind, Option<i64>)> = stmt
        .query_map(params![snapshot_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                crate::db::files::sha256_column(row.get(2)?),
                row.get::<_, FileKind>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // ADR-0012, 2026-10-07 item 24 (#378): the unit's own dotfile is not
    // content. `unit tag`/`unit rename`/a `[policy]` edit rewrite it, and
    // the same Version must still stage, so it is neither size-checked
    // against the snapshot, compared with a sha256 baseline, nor reported
    // NEW, and its absence is not MISSING. tar still archives it, so its
    // hash (from the stream, at the size it has now) is recorded by the first
    // stage of a Version as for any file.
    let is_dotfile = crate::unit::dotfile::is_unit_dotfile;
    let all_entries: Vec<_> = all_entries
        .into_iter()
        .filter(|(p, ..)| !is_dotfile(p))
        .collect();

    // The source as it is now, with the stage's patterns: the NEW check
    // below.
    let (_, _, disk_entries) = super::walk_directory(source_path, global_excludes)?;
    let manifest_paths: HashSet<&str> = all_entries.iter().map(|(p, ..)| p.as_str()).collect();
    let mut new_entries: Vec<_> = disk_entries
        .iter()
        .filter(|e| !e.is_dir && !is_dotfile(&e.path) && !manifest_paths.contains(e.path.as_str()))
        .collect();
    new_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let new_files: Vec<&str> = new_entries.iter().map(|e| e.path.as_str()).collect();
    if !new_files.is_empty() {
        // WARN, not error — deliberately weaker than BITROT/MISSING/DIRTY.
        //
        // The design doc (§2.13) files NEW as a `check-integrity` REPORT
        // status, not a stage-time gate, and a gate whose false positives
        // halt legitimate work is worse than no gate. tar is given the
        // snapshot's list, so the file is simply not archived; the warning
        // says so.
        tracing::warn!(
            files = %new_files.join(", "),
            "NEW: file(s) on disk are absent from the snapshot manifest and are not \
             archived by this stage. Re-run `snapshot create` before staging if these \
             should be archived (design §2.13)"
        );
    }

    // Content validation applies to regular files only (issue #33/H7). A
    // symlink's recorded size is its target string's length, and opening a
    // FIFO with no writer blocks forever: both are recorded, never hashed.
    let mut regular: HashMap<&str, (i64, Option<&String>, Option<i64>)> = all_entries
        .iter()
        .filter(|(_, _, _, kind, _)| *kind == FileKind::Regular)
        .map(|(path, size, sha, _, mtime)| (path.as_str(), (*size, sha.as_ref(), *mtime)))
        .collect();

    let mut files = Vec::with_capacity(regular.len());
    for entry in disk_entries.iter().filter(|e| !e.is_dir) {
        if is_dotfile(&entry.path) {
            if entry.file_type == "regular" {
                files.push(PlannedFile {
                    rel_path: entry.path.clone(),
                    expected_size: entry.size,
                    baseline: None,
                    mtime_moved: false,
                });
            }
            continue;
        }
        if let Some((size, baseline, mtime)) = regular.remove(entry.path.as_str()) {
            let mtime_moved =
                check_source_size(&base.join(on_disk(&entry.path)), &entry.path, size, mtime)?;
            // Review 16 WP-12 (ruled 2026-12-22): on a version's first
            // stage no sha256 is recorded, so [`judge_against_baselines`]
            // has nothing to hold the stream against, and an edit at the
            // same size would be staged under the snapshot's version with
            // the edited bytes. The moved mtime is the only mark there is:
            // it refuses here, before tar, as a size change does. (With a
            // baseline the stream's hash decides, and a file only touched
            // still stages.)
            if mtime_moved && baseline.is_none() {
                return Err(TapectlError::Other(format!(
                    "DIRTY: source file changed since the snapshot: {} — its mtime moved, \
                     and this version has never been staged, so no sha256 is recorded to \
                     tell an edit at the same size ({size} bytes) from a file only touched. \
                     Take a new snapshot (`tapectl snapshot create <unit>`) and stage that \
                     instead.",
                    entry.path
                )));
            }
            files.push(PlannedFile {
                rel_path: entry.path.clone(),
                expected_size: size,
                baseline: baseline.cloned(),
                mtime_moved,
            });
        }
    }
    // What the walk did not find, in manifest order: MISSING (refused here),
    // or on disk but excluded since the snapshot. tar is given the
    // snapshot's list, which holds such a file; but the unit's patterns now
    // say it is not part of the unit, so the snapshot no longer describes
    // the unit (issue #464): refuse, and a new snapshot is the remedy.
    let mut excluded_since: Vec<&str> = Vec::new();
    for (path, _, _, kind, _) in &all_entries {
        if *kind != FileKind::Regular {
            continue;
        }
        if let Some((size, _, mtime)) = regular.remove(path.as_str()) {
            check_source_size(&base.join(on_disk(path)), path, size, mtime)?;
            excluded_since.push(path);
        }
    }
    if !excluded_since.is_empty() {
        return Err(TapectlError::Other(format!(
            "the snapshot lists {} the unit's exclude patterns now exclude: {}. The snapshot \
             no longer describes the unit as its patterns say: take a new snapshot (`tapectl snapshot create \
             <unit>`) and stage that, or remove the exclude.",
            count_of_files(excluded_since.len()),
            named_files(&excluded_since),
        )));
    }
    Ok(SourcePlan { files })
}

/// Where the symbolic link at `path` leads, never followed, in the escaped
/// form a snapshot records.
pub(crate) fn link_target(path: &Path) -> std::io::Result<String> {
    Ok(crate::volume::index::escape_os(std::fs::read_link(path)?.as_os_str()).into_owned())
}

/// The first entry of version `snapshot_id` that is not at `source_path` as
/// the version recorded it, by metadata alone, and how; `None` where all are.
/// What [`plan`] and the baselines would refuse, for a caller that only
/// advises: a moved modified time is a change here, whether or not the
/// content is the same.
pub(crate) fn first_change(
    conn: &Connection,
    snapshot_id: i64,
    source_path: &str,
) -> Result<Option<String>> {
    let base = Path::new(source_path);
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.size_bytes, fv.kind, fv.mtime_ns, fv.link_target FROM {}
         WHERE fv.snapshot_id = ?1 AND fv.kind <> 0
         ORDER BY fv.path_id",
        crate::db::files::VERSION_FILES
    ))?;
    let mut rows = stmt.query(params![snapshot_id])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        if crate::unit::dotfile::is_unit_dotfile(&path) {
            continue;
        }
        let (size, kind): (i64, FileKind) = (row.get(1)?, row.get(2)?);
        let mtime: Option<i64> = row.get(3)?;
        let full = base.join(on_disk(&path));
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(format!("{path} is not there")));
            }
            Err(e) => return Ok(Some(format!("{path} cannot be looked at: {e}"))),
        };
        // A link by its target alone, where the version recorded one.
        let recorded_target: Option<String> = row.get(4)?;
        if kind == FileKind::Symlink
            && recorded_target.is_some_and(|was| link_target(&full).ok() != Some(was))
        {
            return Ok(Some(format!("{path} is not a link to where it led")));
        }
        if kind != FileKind::Regular {
            continue;
        }
        if !meta.is_file() || i64::try_from(meta.len()).ok() != Some(size) {
            return Ok(Some(format!("{path} has another size")));
        }
        let now = crate::db::files::mtime_ns_of(&meta);
        if mtime.is_some() && !crate::db::files::mtime_agrees(mtime, now) {
            return Ok(Some(format!("{path} has another modified time")));
        }
    }
    Ok(None)
}

/// `1 file`, `3 files`.
fn count_of_files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// How many file names a refusal spells out before summarising the rest.
const NAMED_FILES: usize = 10;

/// The first [`NAMED_FILES`] of `paths`, comma-separated, and a count of the
/// rest.
fn named_files<S: AsRef<str>>(paths: &[S]) -> String {
    let shown: Vec<&str> = paths.iter().take(NAMED_FILES).map(AsRef::as_ref).collect();
    let mut text = shown.join(", ");
    if paths.len() > NAMED_FILES {
        text.push_str(&format!(" and {} more", paths.len() - NAMED_FILES));
    }
    text
}

/// Each stream hash against the version's recorded sha256, for every path
/// but the unit's dotfile (#562): `stage create`'s step 6, after
/// `archive::recheck` has found every entry as it was before tar ran. This
/// is the archival commitment point (issue #32/H6; design §2.13: "staging
/// is the archival commitment point — full sha256 every time"): [`plan`]
/// has refused a file at another size than the snapshot's, so a difference
/// here is content drift at a constant size — BITROT suspected, not an
/// edit — and refuses the stage:
///
///   - no baseline yet                  -> fine here ([`plan`] has refused a
///     file whose mtime moved since the snapshot, review 16 WP-12):
///     `stage create` establishes
///     it from the file table (`staging::backfill_checksums`, whose own
///     `sha256 IS NULL` guard is what prevents overwriting a baseline)
///   - baseline matches                 -> fine
///   - baseline differs, SAME size      -> BITROT suspected: refuse to stage;
///     DIRTY instead where the file's mtime moved since the snapshot (an
///     edit at the same size; review 15 B6-4, ADR-0012 item 208)
///   - baseline differs, size DIFFERS   -> DIRTY, refused earlier by [`plan`]
///     (see [`check_source_size`])
///   - a manifest file absent from disk -> MISSING, refused by [`plan`]
pub(crate) fn judge_against_baselines(plan: &SourcePlan, rows: &[Row]) -> Result<()> {
    let baselines = plan.baselines();
    let moved = plan.moved();
    for row in rows {
        let Some(sha) = row.sha256 else { continue };
        if !crate::unit::dotfile::is_unit_dotfile(&row.path) {
            if let Some(baseline) = baselines.get(row.path.as_str()) {
                let hex = crate::db::files::sha256_to_hex(&sha);
                if *baseline != hex && moved.contains(row.path.as_str()) {
                    return Err(TapectlError::Other(format!(
                        "DIRTY: source file edited since the snapshot: {} — its sha256 differs \
                         at the same size ({} bytes) and its mtime moved, as an edit moves it. \
                         Take a new snapshot (`tapectl snapshot create <unit>`) and stage that \
                         instead.",
                        row.path, row.size
                    )));
                }
                if *baseline != hex {
                    return Err(TapectlError::Other(format!(
                        "BITROT suspected: {} — sha256 differs at an unchanged size ({} \
                         bytes): baseline={baseline}, current={hex}. Refusing to stage; \
                         investigate before re-staging (`tapectl unit check-integrity <unit>` \
                         checks every file against its recorded baseline).",
                        row.path, row.size
                    )));
                }
            }
        }
    }
    Ok(())
}

/// What a file's metadata said: what a recheck compares afterwards
/// (`archive::recheck`). A
/// write moves the change time, which no unprivileged writer can set back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) ctime_ns: i128,
}

impl Seen {
    pub(crate) fn of(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        }
    }
}

/// The DIRTY refusal for a file that changed while staging read it.
pub(crate) fn changed_while_staging(rel_path: &str, what: &str) -> TapectlError {
    TapectlError::Other(format!(
        "DIRTY: source file changed while staging read it: {rel_path} ({what}). Its \
         recorded sha256 would not be of the bytes archived, so nothing was staged. \
         Stage again once the source is quiet; if the change is real, take a new \
         snapshot (`tapectl snapshot create <unit>`) and stage that."
    ))
}

pub(crate) fn now_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// A file whose change time is this close to (or after) the moment its
/// hash began may have been written again within the same timestamp tick
/// without its times moving — git's "racy" case. Two seconds covers the
/// coarsest timestamps a source filesystem plausibly has.
pub(crate) const RACY_WINDOW_NS: i128 = 2_000_000_000;

/// Stat `full_path` and confirm its current size matches `expected_size`
/// (the size recorded in the manifest at snapshot time) — a plain
/// `metadata()` call, no read (H9 remainder, issue #84): fails fast on a
/// missing or already-changed file before any I/O is spent hashing it.
///
/// Doubles as two of the issue #32/H6 classifications, both unconditional
/// on whether a sha256 baseline exists (they only need a size comparison):
///   - NotFound             -> MISSING (unchanged wording/behavior — this
///     already errored before #32; not touched here).
///   - size mismatch        -> DIRTY: a real edit changed both size and
///     content. Deliberately kept out of [`judge_against_baselines`]' BITROT
///     wording (and vice versa) so the two outcomes can never be
///     conflated — full dirty-detection machinery (`unit info --dirty`,
///     `mark-tape-only`'s guard) is issue #36's scope, not this one's.
///
/// Returns whether the file's mtime moved since `recorded_mtime_ns`
/// ([`crate::db::files::mtime_agrees`]; review 15 B6-4). A size change whose
/// mtime did not move is no edit's mark: it is not called DIRTY but sent to
/// `unit check-integrity`, as that command calls it SIZE_MISMATCH (ADR-0012
/// item 224). With no recorded mtime a size change stays DIRTY.
fn check_source_size(
    full_path: &Path,
    rel_path: &str,
    expected_size: i64,
    recorded_mtime_ns: Option<i64>,
) -> Result<bool> {
    let metadata = std::fs::metadata(full_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            TapectlError::Other(format!("source file missing: {rel_path}"))
        } else {
            TapectlError::Other(format!("cannot access source file: {rel_path} ({e})"))
        }
    })?;

    let now = crate::db::files::mtime_ns_of(&metadata);
    let mtime_moved =
        recorded_mtime_ns.is_some() && !crate::db::files::mtime_agrees(recorded_mtime_ns, now);
    if metadata.len() as i64 != expected_size && recorded_mtime_ns.is_some() && !mtime_moved {
        return Err(TapectlError::Other(format!(
            "source file size changed at its recorded mtime: {rel_path} (expected \
             {expected_size} bytes, found {} bytes). An edit moves the mtime and this one did \
             not, so this may be damage: investigate before staging (`tapectl unit \
             check-integrity <unit>` checks every file against the snapshot).",
            metadata.len()
        )));
    }
    if metadata.len() as i64 != expected_size {
        return Err(TapectlError::Other(format!(
            "DIRTY: source file size changed: {rel_path} (expected {expected_size} bytes, \
             found {} bytes) — a real edit (size and content both differ) since the \
             snapshot was taken. Take a new snapshot (`tapectl snapshot create <unit>`) \
             and stage that instead.",
            metadata.len()
        )));
    }
    Ok(mtime_moved)
}

/// Fixed-size buffer for streaming source-file validation (H9 remainder,
/// issue #84) — same 128 KiB convention as `encrypt_file_streaming`'s
/// `STREAM_COPY_BUFFER` (`src/staging/mod.rs`) and
/// `volume::layout_model::hash_file`. Peak RAM for `hash_source_file` is
/// this buffer alone, never the size of the file being validated.
const VALIDATE_STREAM_BUFFER: usize = 128 * 1024;

/// Stream-hash `full_path`, returning `(sha256_hex, bytes_read)` — reuses
/// `util::HashingReader` in a fixed-size buffer loop exactly as
/// `encrypt_file_streaming` does (H9 remainder, issue #84), so this never
/// holds more than `VALIDATE_STREAM_BUFFER` of the file in RAM regardless of
/// its size. The byte count is returned alongside the hash (not just the
/// hash) so the caller can detect a file that changed size during this very
/// read.
///
/// `pub(crate)` (issue #32/H6): `cli::operations::unit_check_integrity` was
/// the last whole-file `fs::read` site (H9-class); it now streams through
/// this exact function instead of growing a second implementation, so the
/// two call sites can never disagree about what a file's sha256 is.
///
/// Defense in depth (issue #33/H7): [`plan`]'s own `file_type` filter is
/// the primary guard, but this function refuses to `File::open`
/// anything that isn't confirmed a regular file, independent of any
/// caller's filtering. `symlink_metadata` (never follows) runs first and
/// unconditionally — a FIFO with no writer blocks `File::open` forever
/// with no timeout, so that call must never be reached for anything else.
pub(crate) fn hash_source_file(full_path: &Path, rel_path: &str) -> Result<(String, i64)> {
    let meta = std::fs::symlink_metadata(full_path)
        .map_err(|e| TapectlError::Other(format!("cannot stat source file: {rel_path} ({e})")))?;
    if !meta.is_file() {
        return Err(TapectlError::Other(format!(
            "refusing to read non-regular file: {rel_path} — symlinks/FIFOs/sockets/devices \
             are never content-validated"
        )));
    }

    let file = std::fs::File::open(full_path)
        .map_err(|e| TapectlError::Other(format!("cannot open source file: {rel_path} ({e})")))?;
    let mut reader = HashingReader::new(file);
    let mut buf = [0u8; VALIDATE_STREAM_BUFFER];
    let mut total: i64 = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as i64;
    }
    Ok((reader.finalize_hex(), total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use tempfile::TempDir;

    /// `files` is `(path, size_bytes, sha256_baseline)` — the third element
    /// seeds `files.sha256` as it would stand after
    /// a *previous* successful stage (issue #32/H6): `None` simulates a
    /// snapshot that has never been staged (no baseline yet — the
    /// commitment point hasn't happened); `Some(hex)` simulates a re-stage
    /// with an already-established baseline to compare against.
    fn setup_conn_with_snapshot(files: &[(&str, i64, Option<&str>)]) -> (Connection, i64) {
        // Full ordered migration chain (issue #44) — this used to hand-apply
        // 001 + 005 directly, skipping 002-004. That was non-contiguous: any
        // schema fact 002-004 establish (e.g. the FTS5 `files_fts` shadow
        // table + triggers from 002) was silently absent here while every
        // other real code path already went through the full chain.
        let conn = crate::db::open_memory().unwrap();

        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'u', ?1, 'mtime_size', 1, 'active')",
            [tid],
        )
        .unwrap();
        let uid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp')",
            [uid],
        )
        .unwrap();
        let sid = conn.last_insert_rowid();

        for (path, size, sha) in files {
            // file_type = 'regular' unconditionally: every existing caller of
            // this helper plants a genuine regular-file scenario. Symlink/
            // special rows for the issue #33/H7 tests go through
            // `insert_nonregular_file` instead, which takes file_type
            // explicitly.
            crate::db::files::fixture::insert(&conn, sid, path, *size, "regular", *sha);
        }
        (conn, sid)
    }

    /// The paths [`plan`] will have tar read and judge by content.
    fn planned(plan: &SourcePlan) -> Vec<&str> {
        plan.files.iter().map(|f| f.rel_path.as_str()).collect()
    }

    /// A regular file's row as tar's stream fills it in (path, size and
    /// sha256): what [`judge_against_baselines`] reads.
    fn streamed(path: &str, content: &[u8]) -> Row {
        Row {
            kind: crate::volume::filetable::Kind::File,
            slice: 1,
            start: 0,
            end: 1024,
            size: content.len() as u64,
            sha256: Some(Sha256::digest(content).into()),
            path: path.to_string(),
            link: None,
        }
    }

    #[test]
    fn validate_source_missing_file_errors() {
        // MISSING classification (issue #32): a manifest file absent from
        // disk. This already errored before #32 — preserved verbatim.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("present.txt"), b"ok").unwrap();

        let (conn, sid) =
            setup_conn_with_snapshot(&[("present.txt", 2, None), ("missing.txt", 10, None)]);
        let err = plan(&conn, sid, tmp.path().to_str().unwrap(), &[])
            .err()
            .unwrap();
        let msg = format!("{err}");
        assert!(
            msg.contains("missing.txt"),
            "expected error to mention missing file, got: {msg}"
        );
    }

    #[test]
    fn validate_source_size_mismatch_errors() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("growing.txt"), b"actually longer").unwrap();

        let (conn, sid) = setup_conn_with_snapshot(&[("growing.txt", 3, None)]);
        let err = plan(&conn, sid, tmp.path().to_str().unwrap(), &[])
            .err()
            .unwrap();
        let msg = format!("{err}");
        assert!(msg.contains("size changed"), "got: {msg}");
        // H9 remainder (issue #84): the size check moved from a whole-file
        // `fs::read` to a `metadata()` stat, but the error must still name
        // the file — this is operator-facing.
        assert!(
            msg.contains("growing.txt"),
            "error must name the file, got: {msg}"
        );
    }

    // --- Bitrot commitment point (issue #32/H6) ---------------------------
    //
    // The source check used to compute a fresh sha256 for every file and
    // compare it against *nothing* — the query never even selected
    // `sha256`. These tests drive the full classification the fix adds
    // ([`plan`] by size, [`judge_against_baselines`] by the stream's hash):
    // baseline-absent (commitment point), baseline-matches, baseline-differs
    // at the SAME size (bitrot — refuse to stage), baseline-differs at a
    // DIFFERENT size (dirty — #36's scope, not bitrot), and on-disk files
    // the manifest never saw (NEW — refuse to stage, per the issue's own
    // remediation text: "diff walked set vs manifest for NEW/MISSING").

    #[test]
    fn first_stage_establishes_a_baseline_where_none_existed() {
        // The commitment point itself: no `files.sha256` recorded yet ⇒
        // this is normal, not an error, and the hash computed here is what
        // `backfill_checksums` will use to establish the baseline.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();

        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, None)]);
        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        assert_eq!(planned(&plan), vec!["a.txt"]);
        let rows = [streamed("a.txt", b"hello")];
        judge_against_baselines(&plan, &rows).unwrap();
        let path = rows[0].path.as_str();
        let hex = crate::db::files::sha256_to_hex(&rows[0].sha256.unwrap());
        assert_eq!(
            hex,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let (on_disk_hex, _) = hash_source_file(&tmp.path().join("a.txt"), "a.txt").unwrap();
        assert_eq!(hex, on_disk_hex, "the row's hash is the file's");

        // stage_create's backfill step, over a file table of this hash:
        // there is nothing to protect yet, so this must write.
        let set =
            crate::staging::tests::stage_set_with_file_table(&conn, sid, &[(path, Some(&hex))]);
        crate::staging::backfill_checksums(&conn, set).unwrap();
        let stored: Option<String> = crate::db::files::fixture::sha256(&conn, sid, "a.txt");
        assert_eq!(stored.as_deref(), Some(hex.as_str()));
    }

    #[test]
    fn restage_with_unchanged_content_passes_and_baseline_is_untouched() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        let baseline = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, Some(baseline))]);
        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let rows = [streamed("a.txt", b"hello")];
        judge_against_baselines(&plan, &rows).unwrap();
        let path = rows[0].path.as_str();
        let hex = crate::db::files::sha256_to_hex(&rows[0].sha256.unwrap());
        // The file on disk, hashed, is the baseline: the content really is
        // unchanged (the row above is built from the same literal, so
        // comparing it alone with the baseline would prove nothing).
        let (on_disk_hex, _) = hash_source_file(&tmp.path().join("a.txt"), "a.txt").unwrap();
        assert_eq!(on_disk_hex, baseline, "the file on disk is the baseline's");
        assert_eq!(hex, on_disk_hex, "the row's hash is the file's");

        let set =
            crate::staging::tests::stage_set_with_file_table(&conn, sid, &[(path, Some(&hex))]);
        crate::staging::backfill_checksums(&conn, set).unwrap();
        let stored: Option<String> = crate::db::files::fixture::sha256(&conn, sid, "a.txt");
        assert_eq!(stored.as_deref(), Some(baseline));
    }

    #[test]
    fn same_size_different_content_is_bitrot_suspected_and_baseline_not_overwritten() {
        // The whole reason issue #32/H6 exists: content changed at a
        // constant size. Must refuse to stage, must name the file and BOTH
        // hashes and the shared size, and must never let the corrupt
        // content's hash reach the baseline.
        let tmp = TempDir::new().unwrap();
        let actual_content = b"HELLO"; // same size as "hello", different bytes
        std::fs::write(tmp.path().join("a.txt"), actual_content).unwrap();
        let stale_baseline = direct_hash(b"hello");
        let current_hex = direct_hash(actual_content);
        assert_ne!(
            stale_baseline, current_hex,
            "test setup must actually differ"
        );

        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, Some(stale_baseline.as_str()))]);
        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let err = judge_against_baselines(&plan, &[streamed("a.txt", actual_content)])
            .err()
            .unwrap();
        let msg = format!("{err}");

        assert!(msg.contains("BITROT"), "must name it BITROT, got: {msg}");
        assert!(msg.contains("a.txt"), "must name the file, got: {msg}");
        // Issue #357: the next step, not an issue number.
        assert!(
            msg.contains("tapectl unit check-integrity") && !msg.contains('#'),
            "must name the command that investigates, got: {msg}"
        );
        assert!(
            msg.contains(stale_baseline.as_str()),
            "must show the baseline hash, got: {msg}"
        );
        assert!(
            msg.contains(current_hex.as_str()),
            "must show the current hash, got: {msg}"
        );
        assert!(
            msg.contains("5 bytes"),
            "must show the shared size, got: {msg}"
        );

        // The baseline must survive completely untouched — the judge itself
        // never writes, but assert directly against the DB so this
        // test also guards against a future refactor that calls backfill
        // unconditionally before checking the result.
        let stored: Option<String> = crate::db::files::fixture::sha256(&conn, sid, "a.txt");
        assert_eq!(stored.as_deref(), Some(stale_baseline.as_str()));
    }

    #[test]
    fn different_size_different_content_is_classified_dirty_not_bitrot() {
        // A real edit (both size and content differ) is DIRTY (#36's
        // scope), never BITROT — the two outcomes must stay distinctly
        // named so they can never be conflated.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"a much longer edited body").unwrap();
        let baseline = direct_hash(b"hello");

        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, Some(baseline.as_str()))]);
        let err = plan(&conn, sid, tmp.path().to_str().unwrap(), &[])
            .err()
            .unwrap();
        let msg = format!("{err}");

        assert!(msg.contains("DIRTY"), "must name it DIRTY, got: {msg}");
        assert!(
            !msg.contains("BITROT"),
            "dirty and bitrot must be mutually exclusive outcomes, got: {msg}"
        );
        assert!(msg.contains("a.txt"), "must name the file, got: {msg}");
        // Issue #357: the remedy, not "tracked separately under issue #36".
        assert!(
            msg.contains("tapectl snapshot create") && !msg.contains('#'),
            "must name the remedy, got: {msg}"
        );
    }

    /// Plants `path` in a one-file snapshot whose version recorded `size`,
    /// the sha256 of `baseline` and an mtime of `mtime_secs` whole seconds.
    fn snapshot_with_mtime(
        path: &str,
        size: i64,
        baseline: &[u8],
        mtime_secs: i64,
    ) -> (Connection, i64) {
        let (conn, sid) = setup_conn_with_snapshot(&[]);
        crate::db::files::fixture::insert_entry(
            &conn,
            sid,
            crate::db::files::FileEntry {
                path: path.to_string(),
                kind: FileKind::Regular,
                size_bytes: size,
                mtime_ns: crate::db::files::mtime_ns_from_secs(mtime_secs),
                sha256: Some(Sha256::digest(baseline).into()),
                link_target: None,
            },
        );
        (conn, sid)
    }

    fn mtime_secs(path: &Path) -> i64 {
        std::fs::metadata(path).unwrap().mtime()
    }

    /// Review 15 B6-4 (ADR-0012 items 208, 224 as `unit check-integrity`
    /// judges them): a same-size hash change whose mtime moved since the
    /// snapshot is an edit, DIRTY, remedied by a new snapshot, not BITROT.
    #[test]
    fn a_same_size_change_with_a_moved_mtime_is_dirty_not_bitrot() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, b"HELLO").unwrap();
        let (conn, sid) = snapshot_with_mtime("a.txt", 5, b"hello", mtime_secs(&f) - 3600);
        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let msg = judge_against_baselines(&plan, &[streamed("a.txt", b"HELLO")])
            .unwrap_err()
            .to_string();
        assert!(msg.contains("DIRTY"), "{msg}");
        assert!(!msg.contains("BITROT"), "{msg}");
        assert!(msg.contains("tapectl snapshot create"), "{msg}");
        assert!(msg.contains("a.txt"), "{msg}");
    }

    /// ...in the same second as well, where the version recorded the
    /// fraction: the file was edited, not damaged.
    #[test]
    fn a_same_second_edit_is_dirty_not_bitrot() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, b"HELLO").unwrap();
        let now = crate::db::files::mtime_ns_of(&std::fs::metadata(&f).unwrap()).unwrap();
        let second = now - now.rem_euclid(1_000_000_000);
        for (recorded, edited) in [(second + 1, now != second + 1), (second, false)] {
            let (conn, sid) = snapshot_with_mtime("a.txt", 5, b"hello", 0);
            conn.execute("UPDATE file_versions SET mtime_ns = ?1", [recorded])
                .unwrap();
            let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
            let msg = judge_against_baselines(&plan, &[streamed("a.txt", b"HELLO")])
                .unwrap_err()
                .to_string();
            assert_eq!(msg.contains("DIRTY"), edited, "{recorded}: {msg}");
            assert_eq!(msg.contains("BITROT"), !edited, "{recorded}: {msg}");
        }
    }

    /// ...and at the recorded mtime it stays BITROT suspected.
    #[test]
    fn a_same_size_change_at_the_recorded_mtime_is_bitrot() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, b"HELLO").unwrap();
        let (conn, sid) = snapshot_with_mtime("a.txt", 5, b"hello", mtime_secs(&f));
        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let msg = judge_against_baselines(&plan, &[streamed("a.txt", b"HELLO")])
            .unwrap_err()
            .to_string();
        assert!(msg.contains("BITROT"), "{msg}");
    }

    /// Review 15 B6-4: a size change at the recorded mtime is not called an
    /// edit (an edit moves the mtime): it is sent to `unit check-integrity`.
    /// One whose mtime moved stays DIRTY.
    #[test]
    fn a_size_change_is_called_an_edit_only_when_the_mtime_moved() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("a.txt");
        std::fs::write(&f, b"hello, longer").unwrap();
        let (conn, sid) = snapshot_with_mtime("a.txt", 5, b"hello", mtime_secs(&f));
        let msg = plan(&conn, sid, tmp.path().to_str().unwrap(), &[])
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains("size changed"), "{msg}");
        assert!(msg.contains("a.txt"), "{msg}");
        assert!(!msg.contains("a real edit"), "{msg}");
        assert!(msg.contains("tapectl unit check-integrity"), "{msg}");

        let (conn, sid) = snapshot_with_mtime("a.txt", 5, b"hello", mtime_secs(&f) - 3600);
        let msg = plan(&conn, sid, tmp.path().to_str().unwrap(), &[])
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains("DIRTY"), "{msg}");
        assert!(msg.contains("tapectl snapshot create"), "{msg}");
    }

    #[test]
    fn new_file_on_disk_not_in_manifest_warns_but_does_not_refuse() {
        // NEW is a WARNING, not a gate — see the rationale at the check
        // itself. The design doc (§2.13) files NEW as a check-integrity
        // report status, so blocking staging on it would halt legitimate
        // work for a file that is genuinely new (not excluded by anything
        // — `stray.tmp` matches neither a dotfile nor a global pattern
        // here), which must still surface as a WARNing, not an error.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(tmp.path().join("stray.tmp"), b"appeared after snapshot").unwrap();
        let baseline = direct_hash(b"hello");
        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, Some(baseline.as_str()))]);

        let out = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]);
        assert!(
            out.is_ok(),
            "a NEW file must warn, not refuse staging: {out:?}"
        );
        let plan = out.unwrap();
        let checksums = planned(&plan);
        assert!(
            checksums.contains(&"a.txt"),
            "the manifest's own file must still be planned: {checksums:?}"
        );
    }

    #[test]
    fn backfill_checksums_sql_guard_refuses_to_overwrite_an_existing_baseline() {
        // Defense in depth: even called directly with a hash that
        // disagrees with an existing baseline — bypassing
        // `judge_against_baselines`' own refusal entirely — the UPDATE's own
        // `sha256 IS NULL` guard must still refuse the write. This is what
        // makes the "(first stage only)" comment literally true rather
        // than a promise nothing enforces.
        let original = "0a".repeat(32);
        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, Some(original.as_str()))]);

        let other = "0b".repeat(32);
        let set = crate::staging::tests::stage_set_with_file_table(
            &conn,
            sid,
            &[("a.txt", Some(&other))],
        );
        crate::staging::backfill_checksums(&conn, set).unwrap();

        let stored: Option<String> = crate::db::files::fixture::sha256(&conn, sid, "a.txt");
        assert_eq!(
            stored,
            Some(original),
            "backfill must never overwrite an existing sha256 baseline"
        );
    }

    #[test]
    fn backfill_checksums_establishes_a_baseline_when_absent() {
        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, None)]);
        let fresh = "0c".repeat(32);
        let set = crate::staging::tests::stage_set_with_file_table(
            &conn,
            sid,
            &[("a.txt", Some(&fresh))],
        );
        crate::staging::backfill_checksums(&conn, set).unwrap();

        let stored: Option<String> = crate::db::files::fixture::sha256(&conn, sid, "a.txt");
        assert_eq!(stored, Some(fresh));
    }

    // --- issue #354: the staging-space lower bound the read yields ---

    #[test]
    fn validate_source_skips_directories() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();
        std::fs::write(tmp.path().join("subdir/f.txt"), b"x").unwrap();

        // Insert a directory row alongside the file — plan must filter it
        // out and not plan it as a file.
        // Full ordered migration chain (issue #44) — see setup_conn_with_snapshot.
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('op', 1, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'u', ?1, 'mtime_size', 1, 'active')",
            [tid],
        )
        .unwrap();
        let uid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/tmp')",
            [uid],
        )
        .unwrap();
        let sid = conn.last_insert_rowid();
        crate::db::files::fixture::insert(&conn, sid, "subdir", 0, "dir", None);
        crate::db::files::fixture::insert(&conn, sid, "subdir/f.txt", 1, "regular", None);

        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let result = planned(&plan);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], "subdir/f.txt");
    }

    // --- H9 remainder (issue #84): validate_source's per-file read used to
    // be a whole-file `std::fs::read`, so the OOM #35 closed for the
    // *encrypted slice* simply moved here, keyed to the largest single
    // *source* file — per `v2-open-questions.md` §7 the media-library
    // workload is folders of 2-15 GB typically dominated by ONE file at
    // ~90%. The fix streams the size check (metadata() only, no read) and
    // the hash (via `util::HashingReader` in fixed chunks, mirroring
    // `encrypt_file_streaming` in `src/staging/mod.rs`), plus a byte-count
    // guard for the TOCTOU window the two-pass split introduces. The tests
    // below exercise the new `check_source_size`/`hash_source_file`/
    // `VALIDATE_STREAM_BUFFER` pieces directly.

    fn direct_hash(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        format!("{:x}", h.finalize())
    }

    #[test]
    fn hash_source_file_matches_direct_sha256_digest_for_content_larger_than_one_buffer() {
        // Content must exceed VALIDATE_STREAM_BUFFER (128 KiB) to prove
        // this isn't a single-`read()` toy case — varied per-line content,
        // not one repeated byte, so the hash reflects the whole input.
        let mut content = Vec::new();
        for i in 0..5000u32 {
            content.extend_from_slice(format!("line {i} of varied source content\n").as_bytes());
        }
        assert!(
            content.len() > VALIDATE_STREAM_BUFFER,
            "test content must exceed one buffer to be meaningful, got {} bytes",
            content.len()
        );

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("big.bin");
        std::fs::write(&path, &content).unwrap();

        let expected_hex = direct_hash(&content);
        let (hex, streamed) = hash_source_file(&path, "big.bin").unwrap();

        assert_eq!(streamed, content.len() as i64);
        assert_eq!(
            hex, expected_hex,
            "streaming hash must equal Sha256::digest of the same bytes \
             (this feeds files.sha256 / the bitrot baseline, issue #32)"
        );

        // Reproduce the *exact* old code verbatim — `Sha256::digest(&data)`
        // followed by the same byte-iteration hex formatting the pre-#84
        // code used (`hash.iter().map(|b| format!("{b:02x}")).collect()`),
        // not just `HashingReader::finalize_hex`'s `{:x}` compared against
        // itself. This is the literal equivalence the fix must preserve:
        // the sha256 hex feeds `files.sha256` and the bitrot baseline
        // (#32), so a formatting drift here would be silently wrong.
        let old_style_hex: String = Sha256::digest(&content)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex, old_style_hex,
            "must match the exact byte-iteration hex the old code produced"
        );
    }

    #[test]
    fn hash_source_file_handles_several_chunks_of_varied_content() {
        // 640 KiB = 5x VALIDATE_STREAM_BUFFER (128 KiB): forces multiple
        // read() loop iterations without staging anything close to a real
        // multi-GB source file in a unit test. Content varies per block
        // (not N copies of one block) so a bug that only reads the first
        // buffer's worth would produce a detectably wrong hash.
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("multi.bin");

        let mut f = std::fs::File::create(&path).unwrap();
        let mut expected_hasher = Sha256::new();
        let mut total_len: u64 = 0;
        for i in 0..20u64 {
            let mut block = vec![0xABu8; 32 * 1024];
            block[0] = (i % 256) as u8;
            block[1] = ((i / 256) % 256) as u8;
            f.write_all(&block).unwrap();
            expected_hasher.update(&block);
            total_len += block.len() as u64;
        }
        drop(f);
        let expected_hex = format!("{:x}", expected_hasher.finalize());

        let (hex, streamed) = hash_source_file(&path, "multi.bin").unwrap();
        assert_eq!(streamed, total_len as i64);
        assert_eq!(hex, expected_hex);
    }

    #[test]
    fn check_source_size_is_instant_and_needs_no_read() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("f.bin");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();

        assert!(check_source_size(&path, "f.bin", 4096, None).is_ok());

        let err = check_source_size(&path, "f.bin", 9999, None).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("size changed"), "got: {msg}");
        assert!(msg.contains("f.bin"), "got: {msg}");
    }

    #[test]
    fn check_source_size_missing_file_names_it() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("nope.bin");

        let err = check_source_size(&path, "nope.bin", 10, None).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("missing"), "got: {msg}");
        assert!(msg.contains("nope.bin"), "got: {msg}");
    }

    #[test]
    fn byte_count_guard_catches_a_file_that_changes_size_after_the_metadata_check() {
        // `check_source_size` then `hash_source_file`, with a gap between
        // them — the TOCTOU window the byte count `hash_source_file`
        // returns lets a caller see. A real wall-clock race between two
        // threads landing precisely in that gap would be inherently
        // timing-dependent (flaky); instead this drives the two calls
        // directly with a real mutation performed in the gap, which is
        // deterministic.
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("shifting.bin");
        std::fs::write(&path, vec![0xCDu8; 4096]).unwrap();

        // Metadata check passes: on-disk size matches the recorded size.
        check_source_size(&path, "shifting.bin", 4096, None).unwrap();

        // File changes size in the gap before the streaming pass runs.
        std::fs::write(&path, vec![0xCDu8; 2048]).unwrap();

        let (_hex, streamed) = hash_source_file(&path, "shifting.bin").unwrap();

        // The byte count actually streamed no longer matches what
        // `check_source_size` verified moments before: `hash_source_file`
        // reports the bytes it read, not the size it was told, so the
        // change does not go unnoticed.
        assert_ne!(
            streamed, 4096,
            "the guard's premise: streamed count must diverge from the pre-checked size"
        );
        assert_eq!(streamed, 2048);
    }

    // --- Symlinks and special files (issue #33/H7) -------------------------
    //
    // `walk_directory` and `validate_source` used to disagree about
    // link-following: the walk recorded a symlink's target-string length as
    // its "size" (never following), while `check_source_size` used
    // `std::fs::metadata` (which DOES follow) to compare against the
    // target's real content size. Any symlink whose name-target length
    // differed from the target's content size produced a false DIRTY (the
    // gate's exact fixture: a 10-character target name pointing at 7 bytes
    // of content). A broken symlink was reported as a missing source file.
    // Opening a FIFO with no writer via `File::open` blocked forever with
    // no timeout. The fix: content validation (size check + sha256) applies
    // to regular files only — symlinks/specials are recorded (file_type +
    // link_target) but excluded from the validation set entirely.

    /// Plants one additional non-regular `files` row
    /// alongside whatever `setup_conn_with_snapshot` already inserted — that
    /// helper hardcodes `file_type = 'regular'` (every existing caller is a
    /// genuine regular-file scenario), so symlink/special rows need their
    /// own insert with an explicit `file_type`/`link_target`.
    fn insert_nonregular_file(
        conn: &Connection,
        snapshot_id: i64,
        path: &str,
        size: i64,
        file_type: &str,
        link_target: Option<&str>,
    ) {
        crate::db::files::fixture::insert_entry(
            conn,
            snapshot_id,
            crate::db::files::FileEntry {
                path: path.to_string(),
                kind: FileKind::from_name(file_type).unwrap(),
                size_bytes: size,
                mtime_ns: None,
                sha256: None,
                link_target: link_target.map(str::to_string),
            },
        );
    }

    #[test]
    fn good_symlink_with_mismatched_target_length_does_not_false_positive_dirty() {
        // Reproduces the mhvtl gate's exact fixture shape: target.txt holds
        // 7 bytes of content, link-ok's target-string "target.txt" is 10
        // characters. Pre-fix, `check_source_size` compared 10
        // (walk_directory's recorded "size" for the symlink) against
        // fs::metadata's followed 7 and raised "DIRTY: source file size
        // changed" — a false positive with nothing actually dirty.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("target.txt"), b"target\n").unwrap();
        std::os::unix::fs::symlink("target.txt", tmp.path().join("link-ok")).unwrap();

        let (conn, sid) = setup_conn_with_snapshot(&[("target.txt", 7, None)]);
        // Matches what walk_directory records for this symlink: size_bytes
        // = meta.len() = len("target.txt") = 10 (lstat's own size for the
        // symlink object — unchanged by this fix; only content
        // *validation* is skipped, not the recorded size, see the commit
        // message for why).
        insert_nonregular_file(&conn, sid, "link-ok", 10, "symlink", Some("target.txt"));

        let result = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]);
        assert!(
            result.is_ok(),
            "a mismatched-length symlink must not produce a false DIRTY: {result:?}"
        );
        let plan = result.unwrap();
        let checksums = planned(&plan);
        assert!(
            checksums.contains(&"target.txt"),
            "the real regular file must still be validated: {checksums:?}"
        );
        assert!(
            !checksums.contains(&"link-ok"),
            "the symlink must be excluded from the validation set: {checksums:?}"
        );
    }

    #[test]
    fn broken_symlink_does_not_error_as_missing() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("target.txt"), b"target\n").unwrap();
        std::os::unix::fs::symlink("does-not-exist.txt", tmp.path().join("dangling")).unwrap();

        let (conn, sid) = setup_conn_with_snapshot(&[("target.txt", 7, None)]);
        insert_nonregular_file(
            &conn,
            sid,
            "dangling",
            15,
            "symlink",
            Some("does-not-exist.txt"),
        );

        let result = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]);
        assert!(
            result.is_ok(),
            "a broken symlink must not error at all — excluded from validation: {result:?}"
        );
        let plan = result.unwrap();
        let checksums = planned(&plan);
        assert!(
            !checksums.contains(&"dangling"),
            "the broken symlink must be excluded from the validation set: {checksums:?}"
        );
    }

    #[test]
    fn special_file_excluded_from_validation_set_without_needing_a_live_fifo_on_disk() {
        // Deliberately does NOT create a real FIFO on disk at this path: if
        // the exclusion filter (the regular-files-only restriction in
        // plan) ever regresses on its own,
        // hash_source_file's independent defense-in-depth guard would still
        // convert a reintroduced special-file lookup into a clean `Err`
        // (nothing exists at this path) — but this test's job is to prove
        // the exclusion itself, not to depend on that second layer, so it
        // never puts a live, writer-less FIFO anywhere a regression could
        // reach `File::open` on it and hang the suite (see the commit
        // message and `hash_source_file_refuses_a_fifo_instead_of_blocking`
        // for the one place a real FIFO is used, which is safe only because
        // it is itself a direct, deterministic call to the guarded
        // function).
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();

        let (conn, sid) = setup_conn_with_snapshot(&[("a.txt", 5, None)]);
        insert_nonregular_file(&conn, sid, "a.fifo", 0, "special", None);

        let plan = plan(&conn, sid, tmp.path().to_str().unwrap(), &[]).unwrap();
        let checksums = planned(&plan);
        assert_eq!(
            checksums.len(),
            1,
            "the special file must be excluded from the validation set: {checksums:?}"
        );
        assert_eq!(checksums[0], "a.txt");
    }

    #[test]
    fn hash_source_file_refuses_a_fifo_instead_of_blocking() {
        // Direct, deterministic call — not a thread race against a hang.
        // Given the fix, hash_source_file's symlink_metadata check runs
        // BEFORE any File::open, so this returns Err immediately by
        // construction; it never reaches the open() call that would
        // otherwise block forever waiting for a writer that will never
        // come. (Do not run this test against the pre-fix code — with no
        // writer ever connecting, it hangs rather than failing; see the
        // commit message.)
        let tmp = TempDir::new().unwrap();
        let fifo_path = tmp.path().join("myfifo");
        nix::unistd::mkfifo(
            &fifo_path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        let result = hash_source_file(&fifo_path, "myfifo");
        assert!(
            result.is_err(),
            "hash_source_file must refuse a FIFO, not block trying to read it: {result:?}"
        );
    }
}
