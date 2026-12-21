//! `restore raw-volume`: dump every file off a tape verbatim, using only
//! what is on the tape itself — the design doc's manifest-based, no-DB-needed
//! emergency path (`tapectl-design-v4_0.md` §5, lines 1223/1929/1943).
//!
//! Deliberately mirrors `volume::verify::volume_identify`'s DB-less shape:
//! `restore_raw_selected` takes no `rusqlite::Connection` anywhere in its call chain.
//! That is the entire point of this command existing — `volume::write::
//! read_slices` already reads slices off a volume, but it is DB-dependent
//! (looks up the volume by label, the unit, and `write_positions` rows); this
//! is the path an heir/operator uses when the catalog is gone.
//!
//! The front index (`ParsedIndexEntry`, `volume/format.rs`) deliberately
//! carries no filename/tenant/unit field — a sacred invariant, no plaintext
//! file may carry tenant/unit names, filenames, `sha256_plain`, or key
//! fingerprints — so dumped files are named from their tape position and
//! type label alone (e.g. `0004_data_slice.bin`), never resolved against the
//! DB for a friendlier name.

use crate::error::IoAt;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::error::{Result, TapectlError};
use crate::store::Store;
use crate::util::{HashingWriter, TruncatingWriter};
use crate::volume::format;
use crate::volume::tape_map::{self, FRONT_INDEX_POSITION};

/// The outcome of dumping one tape file.
#[derive(Debug, Clone)]
pub struct RawFileResult {
    pub position: i32,
    pub type_label: String,
    pub path: PathBuf,
    pub bytes_written: u64,
    /// `Some(true)` = hash matched, `Some(false)` = hash mismatched (a
    /// failure), `None` = the front index carried no `sha256_encrypted` for
    /// this entry (the front index's own self-entry and the seal marker's
    /// self-entry are the only expected cases — unverifiable, not a failure).
    pub verified: Option<bool>,
}

/// The full report for a `restore raw-volume` run.
#[derive(Debug, Clone)]
pub struct RawRestoreReport {
    pub label: String,
    pub uuid: String,
    pub files_dumped: usize,
    pub bytes_written: u64,
    pub verified_count: usize,
    pub mismatched_count: usize,
    pub unverifiable_count: usize,
    pub files: Vec<RawFileResult>,
    /// `Some(K)` when the tape sealed short (#420): its seal, at K+1, says
    /// the tape ended after file K (`volume-format-v3.md` §5.1).
    pub ended_after: Option<u32>,
    /// The planned files after `ended_after` the selection named, as
    /// `(position, front-index type)`: not on this tape, so not read and not
    /// dumped (R3). Not a failure. On a tape with no seal this tapectl
    /// accepts, the planned files from [`Self::end_of_data_at`] on (R2).
    pub not_on_tape: Vec<(i32, String)>,
    /// `Some(p)` when a tape that may end early has no seal this tapectl
    /// accepts and the drive reported END OF DATA at planned file `p` (#490;
    /// `volume-format-v3.md` §5.1 R2): the end of the tape, so `p` and every
    /// later planned file are not on it.
    pub end_of_data_at: Option<i32>,
    /// What the dump could not read on a damaged tape, and what it read
    /// instead (RAW-1, ADR-0012 item 341): a File 0 that did not read or
    /// parse, a front index that did not read, or was not consistent (item
    /// 347 R3), a file that did not read (R8). Empty for a whole tape.
    pub damage: Vec<String>,
    /// The files the selection named that did not read, and so are not
    /// dumped, as `(position, front-index type)` (item 347 R8): the dump
    /// goes on past each, and the command names the `--positions` form that
    /// tries them again ([`retry_positions`]).
    pub unreadable: Vec<(i32, String)>,
}

/// What `restore raw-volume` says of a damaged tape (RAW-1: what it could
/// not read, and what it read instead) and of a tape that ended early (#420:
/// where, and each planned file it did not read, as RESTORE.sh's `--verify`
/// says it, `NOT ON TAPE`, not a failure). Empty for a whole tape that did
/// not end early.
pub fn ending_lines(report: &RawRestoreReport) -> Vec<String> {
    // RAW-1 (ADR-0012 item 341): what a damaged tape did not give, first.
    let mut lines: Vec<String> = report
        .damage
        .iter()
        .map(|line| format!("  DAMAGED: {line}"))
        .collect();
    let first = match (report.ended_after, report.end_of_data_at) {
        (Some(k), _) => format!(
            "  the tape ended early: its seal marker, file {}, says it ended after file {k}; \
             {} after that are not on it (not a failure)",
            k + 1,
            // A dump by the seal's own copy has no plan to count the later
            // files by (Q54): the seal says only where the tape ended.
            if report.not_on_tape.is_empty() {
                "the planned files".to_string()
            } else {
                format!("the {} planned file(s)", report.not_on_tape.len())
            }
        ),
        (None, Some(p)) => format!(
            "  the tape has no seal marker this tapectl accepts, and the drive reported END OF \
             DATA at file {p}: the tape ends there, and the {} planned file(s) from file {p} on \
             are not on it (not a failure)",
            report.not_on_tape.len()
        ),
        (None, None) => return lines,
    };
    lines.push(first);
    lines.extend(
        report
            .not_on_tape
            .iter()
            .map(|(position, kind)| format!("  NOT ON TAPE  file {position:>3}  {kind}")),
    );
    lines
}

impl RawRestoreReport {
    /// True iff every checksum-bearing entry verified — the command's exit
    /// status must reflect this, never report success over a mismatch.
    pub fn all_verified(&self) -> bool {
        self.mismatched_count == 0
    }

    /// Why this dump failed though it returned its report, `None` when it
    /// did not: a checksum that did not verify, or a file the selection
    /// named that did not read (item 349 Q32). The command's exit status
    /// says it (2), and so do the dump's contact and its `restores` row.
    pub fn failure(&self) -> Option<String> {
        let mut why = Vec::new();
        if !self.all_verified() {
            why.push(format!(
                "{} of {} files mismatched",
                self.mismatched_count, self.files_dumped
            ));
        }
        if let Some(list) = retry_positions(self) {
            why.push(format!(
                "{} did not read and {} not dumped (positions {list})",
                crate::render::plural(self.unreadable.len() as i64, "file", "files"),
                if self.unreadable.len() == 1 {
                    "is"
                } else {
                    "are"
                },
            ));
        }
        (!why.is_empty()).then(|| why.join("; "))
    }
}

/// The `--positions` list that tries again the files a dump could not read
/// (item 347 R8): `None` when every file named read.
pub fn retry_positions(report: &RawRestoreReport) -> Option<String> {
    (!report.unreadable.is_empty()).then(|| {
        report
            .unreadable
            .iter()
            .map(|(position, _)| position.to_string())
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// Which files a `restore raw-volume` dumps (issue #417). Empty = every
/// file, the command's original behaviour; otherwise a file is dumped when
/// its position is listed OR its front-index type is (a union, so `--only
/// restore_sh --positions 5` takes both). A full dump of a full cartridge is
/// a terabyte; the heir who wanted RESTORE.sh needed 50 KB of it.
#[derive(Debug, Clone, Default)]
pub struct RawSelection {
    pub positions: Vec<i32>,
    pub types: Vec<String>,
}

/// The type labels a front index uses (`layout_model::ZoneKind::type_label`),
/// the closed set `--only` accepts.
pub const RAW_TYPES: &[&str] = &[
    "id_thunk",
    "system_guide",
    "restore_sh",
    "front_index",
    "tenant_envelope",
    "operator_envelope",
    "operator_envelope_backup",
    "tenant_envelope_backup",
    "data_slice",
    "seal_marker",
];

impl RawSelection {
    /// Every file.
    pub fn all() -> Self {
        Self::default()
    }

    fn is_all(&self) -> bool {
        self.positions.is_empty() && self.types.is_empty()
    }

    /// Whether every file this names is one of files 0 to 3, at fixed
    /// positions by format (RAW-1): such a dump needs no plan.
    fn fixed_only(&self) -> bool {
        !self.is_all()
            && self.types.iter().all(|t| FIXED_FILES.contains(&t.as_str()))
            && self
                .positions
                .iter()
                .all(|p| (0..FIXED_FILES.len() as i32).contains(p))
    }

    /// Whether this names the fixed file at `position` (0 to 3).
    fn selects_fixed(&self, position: usize) -> bool {
        self.is_all()
            || self.positions.contains(&(position as i32))
            || self.types.iter().any(|t| t == FIXED_FILES[position])
    }

    fn selects(&self, entry: &format::ParsedIndexEntry) -> bool {
        self.is_all()
            || self.positions.contains(&entry.position)
            || self.types.contains(&entry.type_label)
    }

    /// Refuse a type outside [`RAW_TYPES`] by name, before the tape is
    /// touched: a misspelt `--only` would otherwise dump nothing and pass.
    pub fn check_types(&self) -> Result<()> {
        for t in &self.types {
            if crate::volume::layout_model::ZoneKind::from_type_label(t).is_none() {
                return Err(TapectlError::Other(format!(
                    "--only {t}: not a file type a front index uses; one of {}",
                    RAW_TYPES.join(", ")
                )));
            }
        }
        Ok(())
    }
}

/// [`restore_raw_selected`] with every file selected ([`RawSelection::all`]).
/// Test-only (item 347 A7): `restore raw-volume` calls the `_selected` form,
/// through [`crate::volume::restore::restore_raw_volume`].
#[cfg(test)]
pub fn restore_raw(
    store: &mut dyn Store,
    dest: &Path,
    expect_label: Option<&str>,
) -> Result<RawRestoreReport> {
    restore_raw_selected(store, dest, expect_label, &RawSelection::all())
}

/// Dump the files `selection` names ([`RawSelection::all`] is every one)
/// off a tape verbatim into `dest`, using only what File 0
/// (the ID thunk) and File 3 (the front index) self-report. No `Connection`,
/// no DB lookup of any kind.
///
/// If `expect_label` is given and disagrees with the tape's own reported
/// label, refuses before dumping anything (the wrong-tape guard — an operator
/// dumping to disk should not silently get a different volume).
///
/// Streams every selected content file straight from tape to disk through a
/// `TruncatingWriter<HashingWriter<BufWriter<File>>>` — never buffers a whole
/// slice in memory (the H9 whole-object OOM class, issues #32/#35/#87). Peak
/// memory is a fixed number of blocks — `TapeStore`'s read queue
/// (`pipeline::QUEUE_BYTES`, issue #390) — never the file size.
///
/// Takes an already-open `store` (ADR-0006) rather than a device path — the
/// caller opens `TapeStore::open_read` (or, in tests, hands in a `MemStore`
/// built by [`tests::build_synthetic_tape`]), so this function's own logic is
/// the test surface directly, with no private twin re-implementing the walk.
///
/// A position `selection` lists (issue #417) that the plan does not have is
/// refused after the plan is read and before anything is written.
///
/// RAW-1 (ADR-0012 item 341): a damaged tape dumps what it can, as every
/// other reader of it reads on (`volume-format-v3.md` §1.2 rule 2). A File 0
/// that does not read, or reads and does not parse, leaves the label, the
/// uuid and the pointers unknown; the front index is File 3 by format, and
/// the label is its. A front index that does not read gives way to the seal
/// marker's own copy of it, found by File 0's pointer (or by File 3's, when
/// File 0 gives none and File 3 is inconsistent). A selection of files
/// 0 to 3 only (`--only restore_sh`) needs neither: they are at fixed
/// positions. What could not be read is in [`RawRestoreReport::damage`].
pub fn restore_raw_selected(
    store: &mut dyn Store,
    dest: &Path,
    expect_label: Option<&str>,
    selection: &RawSelection,
) -> Result<RawRestoreReport> {
    selection.check_types()?;
    let mut damage: Vec<String> = Vec::new();
    // Files that did not read here: not read again, and not dumped.
    let mut unreadable: Vec<i32> = Vec::new();
    // Of those, and of the files the dump below cannot read, the ones the
    // selection names (item 347 R8).
    let mut not_read: Vec<(i32, String)> = Vec::new();
    // File 0: the ID thunk. Small and bounded (plain TOML text), so buffering
    // it into a Vec here (like `volume_identify` does) is fine — only the
    // per-content-file loop below needs to stream.
    // Bounded (issue #400): read no further than `SMALL_FILE_CAP`.
    let thunk_text = match tape_map::read_file0(store) {
        Ok(bytes) => Some(tape_map::File0::text_of(&bytes)),
        Err(e) => {
            damage.push(format!(
                "File 0 (the ID thunk) did not read, and is not dumped: {e}"
            ));
            unreadable.push(0);
            if selection.selects_fixed(0) {
                not_read.push((0, FIXED_FILES[0].to_string()));
            }
            None
        }
    };
    let (identity, pointers) = match &thunk_text {
        None => (None, None),
        Some(text) => {
            // Before anything else of it is interpreted (ADR-0012 item 15):
            // what it states and this tapectl does not know is refused; a
            // damaged File 0 is read on (§1.2 rule 2).
            let tape_map::File0 {
                identity, pointers, ..
            } = tape_map::File0::judge(text.clone())?;
            if let Err(e) = &identity {
                damage.push(format!(
                    "File 0 (the ID thunk) is damaged: its label and uuid did not parse ({e})"
                ));
            }
            if let Err(e) = &pointers {
                damage.push(format!(
                    "File 0 (the ID thunk) is damaged: its [layout] pointers did not parse ({e})"
                ));
            }
            (identity.ok(), pointers.ok())
        }
    };

    let plan = read_plan(
        store,
        pointers.as_ref(),
        identity.as_ref().map(|i| i.label.as_str()),
        selection,
        &mut damage,
        &mut unreadable,
    )?;
    let front_index = FRONT_INDEX_POSITION as usize;
    if unreadable.contains(&(front_index as i32)) && selection.selects_fixed(front_index) {
        not_read.push((front_index as i32, FIXED_FILES[front_index].to_string()));
    }
    let label = identity
        .as_ref()
        .map(|i| i.label.clone())
        .or_else(|| plan.label().map(str::to_string));
    if let Some(expected) = expect_label {
        match &label {
            Some(found) if found == expected => {}
            Some(found) => {
                return Err(TapectlError::Other(format!(
                    "wrong tape: expected label \"{expected}\", found \"{found}\" (uuid {})",
                    identity.as_ref().map_or(UNKNOWN, |i| i.uuid.as_str())
                )))
            }
            None => {
                return Err(TapectlError::Other(format!(
                    "--from {expected}: the tape's label could not be read ({}), so this \
                     cannot be shown to be that tape. Nothing was dumped; run it again \
                     without --from to dump what can be read",
                    damage.join("; ")
                )))
            }
        }
    }
    for line in &damage {
        tracing::warn!("raw-volume: {line}");
    }

    let mut entries = plan.entries();
    for p in &selection.positions {
        if !entries.iter().any(|e| e.position == *p) {
            return Err(TapectlError::Other(format!(
                "--positions {p}: this tape's front index has no file at position {p} \
                 (it lists {} files, positions {}..={})",
                entries.len(),
                entries.first().map_or(0, |e| e.position),
                entries.last().map_or(0, |e| e.position),
            )));
        }
    }
    entries.retain(|e| !unreadable.contains(&e.position));

    // #420 (`volume-format-v3.md` §5.1 R1): on a tape that may end early,
    // where it ended is learnt from its seal before any data slice is read,
    // and nothing after that is read (R3). File 3 is the plan; the seal,
    // found by §1.2 rule 6, says which of its files are on the tape. Only a
    // selection that reaches the slices needs it: every file before the
    // first data slice is on every sealed tape (§5.2 W4). A plan that is
    // the seal's own copy lists only what is on the tape.
    let ending = match &plan {
        Plan::FrontIndex(fi) => end_of_tape(
            store,
            fi,
            pointers.map(|p| p.seal_marker),
            label.as_deref().unwrap_or(&fi.doc.volume),
            &entries,
            selection,
            &mut damage,
        )?,
        Plan::Seal(..) | Plan::Fixed => None,
    };
    // A dump by the seal's own copy of a short seal: the copy lists only
    // what is on the tape, so nothing is partitioned off, but the tape
    // ended early all the same (Q54, ADR-0012 item 352).
    let seal_ended_after = match &plan {
        Plan::Seal(_, ended_after) => *ended_after,
        _ => None,
    };
    let (entries, mut not_on_tape) = match ending {
        None => (entries, Vec::new()),
        Some(k) => {
            let (on, off): (Vec<_>, Vec<_>) = entries
                .into_iter()
                .partition(|e| i64::from(e.position) <= i64::from(k));
            // The seal itself lies at K+1, where the plan put a data slice:
            // it is dumped as the seal marker it is, unverifiable like every
            // seal's own entry.
            let seal = format::ParsedIndexEntry {
                position: (k + 1) as i32,
                type_label: "seal_marker".to_string(),
                size_bytes: None,
                sha256_encrypted: None,
            };
            for p in &selection.positions {
                if i64::from(*p) > i64::from(k) + 1 {
                    return Err(TapectlError::Other(format!(
                        "--positions {p}: this tape ended early, after file {k} (its seal \
                         marker, file {}, says so): file {p} of its plan is not on it. \
                         Nothing was dumped",
                        k + 1
                    )));
                }
            }
            let mut on = on;
            on.push(seal);
            let not_on_tape = off
                .into_iter()
                .filter(|e| selection.selects(e))
                .map(|e| (e.position, e.type_label))
                .collect();
            (on, not_on_tape)
        }
    };
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| selection.selects(e))
        .collect();
    // R2 (#490): with no seal it accepts, a tape that may end early ends at
    // END OF DATA. Only the store's own END OF DATA says so; any other read
    // failure is an unreadable file: recorded, and the dump goes on to the
    // next (item 347 R8).
    // Every Layout 3 tape may end early (`volume-format-v3.md` §1.8).
    let r2 = ending.is_none();
    let mut end_of_data_at = None;

    fs::create_dir_all(dest).at("make the dump folder", dest)?;

    let mut files = Vec::with_capacity(entries.len());
    let mut bytes_written_total: u64 = 0;
    let mut verified_count = 0usize;
    let mut mismatched_count = 0usize;
    let mut unverifiable_count = 0usize;

    for (i, entry) in entries.iter().enumerate() {
        let filename = format!("{:04}_{}.bin", entry.position, entry.type_label);
        let path = dest.join(&filename);
        // DI-10 (#613): written under a temporary name beside the final one,
        // and renamed only once the file is read whole and synced, so a read
        // error never leaves a cut-short dump under a name that says it is
        // the file.
        let partial = dest.join(format!("{filename}.partial"));
        // A stop mid-dump says what the dump found before it, as each below
        // does (ADR-0012 item 349 Q32): the damage so far and the files to
        // try again.
        let file = File::create(&partial)
            .map_err(|e| with_what_went_before(e.into(), &damage, &not_read))?;
        let mut hashing = HashingWriter::new(BufWriter::new(&file));

        let (read, sink_failed) = if let Some(true_len) = entry.size_bytes {
            // Content files carry a known true length; trim block padding as
            // bytes arrive, exactly like `stream_verify_slice_to_staging` /
            // `chain_walk` do for the write-session read paths.
            let mut bounded = TruncatingWriter::new(hashing, true_len);
            let mut sink = KeepsSinkFault::new(&mut bounded);
            let read = store.read_file(entry.position as u32, &mut sink);
            let sink_failed = sink.failed;
            hashing = bounded.into_inner();
            (read, sink_failed)
        } else {
            // The front index's own self-entry (and, on some layouts, the
            // seal marker's) carries no size_bytes — dump the raw on-tape
            // bytes verbatim, untrimmed.
            let mut sink = KeepsSinkFault::new(&mut hashing);
            let read = store.read_file(entry.position as u32, &mut sink);
            (read, sink.failed)
        };
        if let Err(e) = read {
            let read_bytes = hashing.bytes_written();
            drop(hashing);
            drop(file);
            fs::remove_file(&partial)
                .map_err(|e| with_what_went_before(e.into(), &damage, &not_read))?;
            if matches!(e, TapectlError::Interrupted(_)) {
                return Err(e);
            }
            // The destination would not take the bytes (a full or failing
            // `--to`): no fault of the tape's, and one every file after it
            // would meet too. It stops the dump, as a flush or sync failure
            // below does; item 347 R8's dump-past covers a tape file that
            // did not read, not this.
            if sink_failed {
                let e = dump_stopped(e, entry, read_bytes, &path);
                return Err(with_what_went_before(e, &damage, &not_read));
            }
            let at_end = r2
                && store
                    .eod_at_or_before(entry.position as u32)
                    .map_err(|e| with_what_went_before(e, &damage, &not_read))?;
            if !at_end {
                damage.push(not_kept(&e, entry, read_bytes, &path));
                not_read.push((entry.position, entry.type_label.clone()));
                continue;
            }
            // Not on the tape: no dump of it, and nothing read after it.
            end_of_data_at = Some(entry.position);
            not_on_tape.extend(
                entries[i..]
                    .iter()
                    .map(|e| (e.position, e.type_label.clone())),
            );
            break;
        }
        let bytes_written = hashing.bytes_written();
        let actual_hash = hashing.finalize_hex();
        let kept = hashing
            .flush()
            .map_err(TapectlError::from)
            .and_then(|()| crate::staging::make_durable(&file, &partial))
            .and_then(|()| fs::rename(&partial, &path).map_err(TapectlError::from))
            .and_then(|()| crate::staging::make_durable(&file, &path));
        drop(hashing);
        drop(file);
        if let Err(e) = kept {
            let _ = fs::remove_file(&partial);
            let _ = fs::remove_file(&path);
            return Err(with_what_went_before(e, &damage, &not_read));
        }

        let verified = entry.sha256_encrypted.as_deref().map(|expected| {
            let ok = expected == actual_hash;
            if ok {
                verified_count += 1;
            } else {
                mismatched_count += 1;
                tracing::error!(
                    position = entry.position,
                    type_label = %entry.type_label,
                    expected,
                    actual = %actual_hash,
                    path = %path.display(),
                    "raw-volume: checksum mismatch — dumped file kept as forensic evidence"
                );
            }
            ok
        });
        if verified.is_none() {
            unverifiable_count += 1;
        }

        bytes_written_total += bytes_written;
        files.push(RawFileResult {
            position: entry.position,
            type_label: entry.type_label.clone(),
            path,
            bytes_written,
            verified,
        });
    }

    Ok(RawRestoreReport {
        label: label.unwrap_or_else(|| UNKNOWN.to_string()),
        uuid: identity.map_or_else(|| UNKNOWN.to_string(), |i| i.uuid),
        damage,
        unreadable: not_read,
        files_dumped: files.len(),
        bytes_written: bytes_written_total,
        verified_count,
        mismatched_count,
        unverifiable_count,
        files,
        ended_after: ending.or(seal_ended_after),
        not_on_tape,
        end_of_data_at,
    })
}

/// What a dump says of a label or a uuid it could not read (RAW-1).
const UNKNOWN: &str = "(unknown)";

/// Files 0 to 3, in position order: at fixed positions on every tape by
/// format (§1), so they dump with no plan to name them (RAW-1).
const FIXED_FILES: [&str; 4] = ["id_thunk", "system_guide", "restore_sh", "front_index"];

/// Where a dump's list of the tape's files came from (RAW-1).
enum Plan {
    /// File 3, the front index: its bytes as read, and what they say.
    FrontIndex(tape_map::FrontIndex),
    /// The seal marker's own copy of the front index: the files on the
    /// tape, File 3's size and hash among them; and, when the seal is a
    /// short one, the file the tape ended after.
    Seal(format::ParsedSeal, Option<u32>),
    /// No plan read, and none needed: files 0 to 3 at their fixed
    /// positions, with no size to trim to and no hash to verify by.
    Fixed,
}

impl Plan {
    /// The label the plan states.
    fn label(&self) -> Option<&str> {
        match self {
            Plan::FrontIndex(fi) => Some(&fi.doc.volume),
            Plan::Seal(seal, _) => Some(&seal.volume),
            Plan::Fixed => None,
        }
    }

    fn entries(&self) -> Vec<format::ParsedIndexEntry> {
        match self {
            Plan::FrontIndex(fi) => fi.doc.files.clone(),
            Plan::Seal(seal, _) => seal.files.clone(),
            Plan::Fixed => FIXED_FILES
                .iter()
                .enumerate()
                .map(|(position, kind)| format::ParsedIndexEntry {
                    position: position as i32,
                    type_label: (*kind).to_string(),
                    size_bytes: None,
                    sha256_encrypted: None,
                })
                .collect(),
        }
    }
}

/// The plan a dump reads the tape by (RAW-1): File 3; else, for a selection
/// of files 0 to 3 only, their fixed positions; else the seal marker's own
/// copy of the front index, found by File 0's pointer (or, when File 0 gives
/// none and File 3 parses but is not consistent, by File 3's `seal_marker`
/// entry, Q54), accepted by §1.2
/// rule 6 ([`tape_map::accepts`], #644) and naming File 0's label
/// (`file0_label`, when File 0's identity parsed). What did not read is
/// added to `damage`. A seal this tapectl must not read is refused by name
/// (§1.2 rule 1); no plan at all is an error that names what does dump.
fn read_plan(
    store: &mut dyn Store,
    pointers: Option<&format::IdThunkLayoutPointers>,
    file0_label: Option<&str>,
    selection: &RawSelection,
    damage: &mut Vec<String>,
    unreadable: &mut Vec<i32>,
) -> Result<Plan> {
    let mut front_index_plan: Option<u32> = None;
    match tape_map::read_front_index(store, FRONT_INDEX_POSITION) {
        tape_map::FrontIndexRead::Read(fi) => return Ok(Plan::FrontIndex(fi)),
        tape_map::FrontIndexRead::Unparsed { error: e, .. } => {
            damage.push(format!("the front index (file 3) does not parse: {e}"))
        }
        // Item 347 R3: as RESTORE.sh's rung 1, an inconsistent File 3 is no
        // plan; it still read, so it is dumped by the seal's copy.
        tape_map::FrontIndexRead::Inconsistent { index, violations } => {
            damage.push(tape_map::not_consistent(index.position, &violations));
            // Q54 (ADR-0012 item 352): it still read, and its `seal_marker`
            // entry says where to look when File 0 does not.
            front_index_plan = index.seal_plan();
        }
        tape_map::FrontIndexRead::Unreadable(e) => {
            damage.push(format!(
                "the front index (file 3) did not read, and is not dumped: {e}"
            ));
            unreadable.push(FRONT_INDEX_POSITION as i32);
        }
    }
    if selection.fixed_only() {
        damage.push(
            "files 0 to 3 are at fixed positions, and are dumped by them: with no plan to \
             give their sizes and hashes, each is dumped as the tape holds it (block padding \
             included) and is unverified"
                .to_string(),
        );
        return Ok(Plan::Fixed);
    }
    let file0_plan = pointers.and_then(|p| u32::try_from(p.seal_marker).ok());
    let (planned, by_front_index) = match (file0_plan, front_index_plan) {
        (Some(planned), _) => (planned, false),
        (None, Some(planned)) => (planned, true),
        (None, None) => {
            return Err(no_plan(
                damage,
                "File 0 gives no pointer to the seal marker, so the seal's own copy of the \
                 front index cannot be found",
            ))
        }
    };
    // The seal's own copy is taken only from a seal rule 6 accepts where it
    // was found (`tape_map::accepts`, #644): at the planned position, any
    // that parses; before it, a short seal counting the medium, or one this
    // tapectl must not interpret (refused by name below).
    let (position, bytes) = match tape_map::find_seal(store, planned).location {
        crate::store::SealLocation::File { position, bytes } => (position, bytes),
        crate::store::SealLocation::Oversized { position } => {
            return Err(no_plan(
                damage,
                &format!("file {position}, where the seal marker would be, is too large to be one"),
            ))
        }
        crate::store::SealLocation::Absent => {
            return Err(no_plan(damage, "the medium holds no seal marker"))
        }
        crate::store::SealLocation::Unreadable { position, error } => {
            return Err(no_plan(
                damage,
                &format!("the seal marker (file {position}) did not read: {error}"),
            ))
        }
    };
    let seal = format::parse_seal_marker(&String::from_utf8_lossy(&bytes)).map_err(|e| {
        no_plan(
            damage,
            &format!("file {position} is not a seal marker this tapectl reads: {e}"),
        )
    })?;
    if let Some(why) = seal.refusal() {
        return Err(TapectlError::Other(why));
    }
    if !tape_map::accepts(&seal, position, planned) {
        return Err(no_plan(
            damage,
            &tape_map::no_short_seal(position, seal.file_count),
        ));
    }
    // A seal that names another volume than File 0 does is not this tape's,
    // as `catalog rebuild` holds it (#644). With no File 0 label there is
    // nothing to hold it to: the seal's is the label, and `--from` checks it.
    if let Some(label) = file0_label.filter(|label| *label != seal.volume) {
        return Err(no_plan(
            damage,
            &tape_map::names_another_volume(position, &seal.volume, label),
        ));
    }
    if by_front_index {
        damage.push(format!(
            "File 0 gives no pointer to the seal marker: the seal marker was found by the \
             front index's (file 3) plan, at file {planned}"
        ));
    }
    damage.push(format!(
        "the files are dumped by the seal marker's own copy of the front index (file \
         {position})"
    ));
    // A seal before its planned position is a short one (rule 6): the tape
    // ended after the file before it (Q54).
    let ended_after = if position < planned {
        position.checked_sub(1)
    } else {
        None
    };
    Ok(Plan::Seal(seal, ended_after))
}

/// The refusal of a dump that found no plan of the tape's files (RAW-1).
fn no_plan(damage: &[String], why: &str) -> TapectlError {
    TapectlError::Other(format!(
        "restore raw-volume: no list of this tape's files could be read: {}; and {why}. \
         Nothing was dumped. Files 0 to 3 are at fixed positions and dump without one: \
         `--only restore_sh` takes RESTORE.sh, `--positions 0,1,2,3` all four",
        damage.join("; ")
    ))
}

/// A read error part-way through a dumped file (DI-10, #613; item 347 R8):
/// the drive's words, then how much was read and that the cut-short dump was
/// not kept. The dump goes on to the next file.
fn not_kept(
    e: &TapectlError,
    entry: &format::ParsedIndexEntry,
    read_bytes: u64,
    path: &Path,
) -> String {
    format!(
        "file {} ({}) did not read, and is not dumped: {e}: it failed after {read_bytes} \
         bytes; the cut-short dump was not kept ({} was not written)",
        entry.position,
        entry.type_label,
        path.display()
    )
}

/// The error that stops a dump whose destination would not take a file's
/// bytes: the store's words first, then which file, how far it got, and that
/// its cut-short dump was not kept.
fn dump_stopped(
    e: TapectlError,
    entry: &format::ParsedIndexEntry,
    read_bytes: u64,
    path: &Path,
) -> TapectlError {
    let what = format!(
        "file {} ({}) failed after {read_bytes} bytes; the cut-short dump was not kept \
         ({} was not written), and the files before it that read are dumped",
        entry.position,
        entry.type_label,
        path.display()
    );
    match e {
        TapectlError::TapeIo(m) => TapectlError::TapeIo(format!("{m}: {what}")),
        other => TapectlError::Other(format!("{other}: {what}")),
    }
}

/// An error that stops a dump part-way, with what the dump had found before
/// it: the damage so far, and the `--positions` that tries again the files
/// that did not read (item 347 R8), which the run's ending would have named.
fn with_what_went_before(
    e: TapectlError,
    damage: &[String],
    not_read: &[(i32, String)],
) -> TapectlError {
    if damage.is_empty() && not_read.is_empty() {
        return e;
    }
    let mut before: String = damage.iter().map(|d| format!("; DAMAGED: {d}")).collect();
    if !not_read.is_empty() {
        let list: Vec<String> = not_read.iter().map(|(p, _)| p.to_string()).collect();
        before.push_str(&format!(
            "; to try the files that did not read again: `--positions {}`",
            list.join(",")
        ));
    }
    match e {
        TapectlError::TapeIo(m) => TapectlError::TapeIo(format!("{m}{before}")),
        other => TapectlError::Other(format!("{other}{before}")),
    }
}

/// The dump's sink as the store sees it, noting whether the destination
/// itself refused a write: a store turns a sink's error into its own read
/// error (`sink write: ...`), and only this tells the two apart.
struct KeepsSinkFault<W> {
    inner: W,
    failed: bool,
}

impl<W: Write> KeepsSinkFault<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            failed: false,
        }
    }
}

impl<W: Write> Write for KeepsSinkFault<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let wrote = self.inner.write(buf);
        // `write_all` retries an interrupted write; only a real refusal counts.
        self.failed |= matches!(&wrote, Err(e) if e.kind() != std::io::ErrorKind::Interrupted);
        wrote
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let flushed = self.inner.flush();
        self.failed |= matches!(&flushed, Err(e) if e.kind() != std::io::ErrorKind::Interrupted);
        flushed
    }
}

/// Where a tape ended (#420; every Layout 3 tape may end early): `Some(K)`
/// when its seal, found by `volume-format-v3.md` §1.2 rule 6 and accepted
/// there, is a short one; `None` for a full seal and for a selection that
/// reads no data slice (its seal is read in the dump's own pass). A
/// seal this tapectl must not interpret refuses the dump by name (§1.2
/// rule 1). With no seal it accepts, the dump reads on as for an unsealed
/// tape (R2), as before 1.6.0.
///
/// The seal is judged as `catalog rebuild` judges it
/// ([`tape_map::judge_seal_by_both_plans`], #644): looked for where File 0's
/// pointer (`file0_pointer`) plans it and, where File 3's `seal_marker` entry
/// plans it elsewhere, there too (DI-7), and held to this tape's `label`. A
/// seal found by File 3's plan alone is a damaged File 0, added to `damage`
/// in rebuild's words. With no File 0 pointer, File 3's plan is the one.
fn end_of_tape(
    store: &mut dyn Store,
    fi: &tape_map::FrontIndex,
    file0_pointer: Option<i32>,
    label: &str,
    entries: &[format::ParsedIndexEntry],
    selection: &RawSelection,
    damage: &mut Vec<String>,
) -> Result<Option<u32>> {
    // Every Layout 3 tape may end early (`volume-format-v3.md` §1.8): no
    // `requires` entry says so (D1).
    let first_slice = entries
        .iter()
        .filter(|e| e.type_label == "data_slice")
        .map(|e| e.position)
        .min();
    let reaches_slices = first_slice.is_some_and(|first| {
        entries
            .iter()
            .any(|e| e.position >= first && selection.selects(e))
    });
    if !reaches_slices {
        return Ok(None);
    }
    let front_index_plan = fi.seal_plan();
    let Some(file0_pointer) =
        file0_pointer.or_else(|| front_index_plan.and_then(|p| i32::try_from(p).ok()))
    else {
        return Ok(None);
    };
    let (located, found_by_front_index) =
        tape_map::judge_seal_by_both_plans(store, file0_pointer, fi, front_index_plan, label);
    if let Some((file0, plan)) = found_by_front_index {
        // DI-7: `catalog rebuild`'s words (`seal_pointer_lines`), for a dump.
        let line = format!(
            "File 0 says the seal marker is file {file0}, and none seals the tape there; the \
             front index (file 3) plans it at file {plan}, where it was read and binds the \
             front index (volume-format-v3.md §1.2 rule 6). File 0 is damaged: the tape is \
             dumped as its seal says"
        );
        tracing::warn!("raw-volume: {line}");
        damage.push(line);
    }
    match located.verdict {
        format::SealVerdict::Refused(why) => Err(TapectlError::Other(why)),
        format::SealVerdict::Sealed(_) => Ok(located.ended_after),
        format::SealVerdict::Unsealed(why) => {
            tracing::warn!(
                "raw-volume: no seal marker this tapectl accepts ({why}); dumping the files the \
                 front index plans, as for an unsealed tape"
            );
            Ok(None)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::MemStore;
    use crate::volume::layout::{
        generate_file0, generate_front_index, generate_seal_marker, File0Params, FrontIndexFile,
    };
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// Build a small synthetic 6-file MemStore layout: id_thunk, guide,
    /// restore_sh, front_index, one data slice, seal_marker. Mirrors
    /// `format.rs`'s own test fixture shape. Returns the store plus the raw
    /// plaintext bytes of the data slice (position 4) for byte-identity
    /// assertions.
    pub(crate) fn build_synthetic_tape(label: &str, data_bytes: &[u8]) -> MemStore {
        let data_hash = sha256_hex(data_bytes);
        let params = File0Params {
            label,
            uuid: "11111111-2222-3333-4444-555555555555",
            media_type: "LTO-6",
            tapectl_version: "0.2.0",
            nominal_capacity: 1_000_000,
            mam_capacity: 900_000,
            total_files: 6,
            mam_manufacturer: "IBM",
            mam_serial: "SERIAL1",
            mam_length: 1,
            mam_loads: 1,
            created_at: "2026-07-22T20:09:00Z",
            cartridge_identity_source: None,
        };
        let id_thunk_text = generate_file0(&params);
        let guide = b"guide";
        let restore_sh = b"restore-sh";
        // Every entry but the front index's own and the seal's carries its
        // size and hash, as the self-consistency rules ask of a front index
        // (`format::validate_consistency`); a reader takes no other as its
        // plan (item 347 R3).
        let content = |position: i32, type_label: &'static str, bytes: &[u8]| FrontIndexFile {
            position,
            type_label,
            size_bytes: Some(bytes.len() as u64),
            sha256_encrypted: Some(sha256_hex(bytes)),
        };
        let files = vec![
            content(0, "id_thunk", id_thunk_text.as_bytes()),
            content(1, "system_guide", guide),
            content(2, "restore_sh", restore_sh),
            FrontIndexFile {
                position: 3,
                type_label: "front_index",
                size_bytes: None,
                sha256_encrypted: None,
            },
            FrontIndexFile {
                position: 4,
                type_label: "data_slice",
                size_bytes: Some(data_bytes.len() as u64),
                sha256_encrypted: Some(data_hash),
            },
            FrontIndexFile {
                position: 5,
                type_label: "seal_marker",
                size_bytes: Some(1),
                sha256_encrypted: None,
            },
        ];

        let front_index_text = generate_front_index(label, &files);
        let seal_text = generate_seal_marker(label, files.len() as i32, "unused", &files);

        let block_size = 512;
        let mut store = MemStore::new(block_size);
        // Position 0: id thunk
        store
            .execute(
                &mut id_thunk_text.as_bytes(),
                id_thunk_text.len() as u64,
                false,
            )
            .unwrap();
        // Position 1: guide (dummy)
        store
            .execute(&mut &guide[..], guide.len() as u64, false)
            .unwrap();
        // Position 2: restore.sh (dummy)
        store
            .execute(&mut &restore_sh[..], restore_sh.len() as u64, false)
            .unwrap();
        // Position 3: front index
        store
            .execute(
                &mut front_index_text.as_bytes(),
                front_index_text.len() as u64,
                false,
            )
            .unwrap();
        // Position 4: data slice
        store
            .execute(&mut &data_bytes[..], data_bytes.len() as u64, false)
            .unwrap();
        // Position 5: seal marker
        store
            .execute(&mut seal_text.as_bytes(), seal_text.len() as u64, true)
            .unwrap();

        store
    }

    #[test]
    fn dumps_every_file_byte_identical_with_position_type_names() {
        let data = b"hello world, this is the plaintext of a synthetic data slice".to_vec();
        let mut store = build_synthetic_tape("RAW01", &data);
        let tmp = TempDir::new().unwrap();

        let report = restore_raw(&mut store, tmp.path(), None).unwrap();

        assert_eq!(report.label, "RAW01");
        assert_eq!(report.files_dumped, 6);
        assert!(report.all_verified());
        assert_eq!(report.mismatched_count, 0);

        let slice_path = tmp.path().join("0004_data_slice.bin");
        assert!(slice_path.exists());
        let on_disk = fs::read(&slice_path).unwrap();
        assert_eq!(on_disk, data, "dumped bytes must be byte-identical");

        // Naming scheme: position (4-digit, zero-padded) + type label.
        assert!(tmp.path().join("0000_id_thunk.bin").exists());
        assert!(tmp.path().join("0003_front_index.bin").exists());
        assert!(tmp.path().join("0005_seal_marker.bin").exists());
    }

    /// Issue #417: `--only`/`--positions` dump only what they name — an heir
    /// fetching RESTORE.sh no longer dumps every slice of a full cartridge.
    #[test]
    fn a_selection_dumps_only_the_files_it_names() {
        let data = b"slice bytes".to_vec();
        let tmp = TempDir::new().unwrap();
        let mut store = build_synthetic_tape("RAWSEL", &data);
        let only_script = RawSelection {
            positions: vec![],
            types: vec!["restore_sh".into()],
        };
        let report = restore_raw_selected(&mut store, tmp.path(), None, &only_script).unwrap();
        assert_eq!(report.files_dumped, 1);
        assert_eq!(report.files[0].position, 2);
        assert!(report.all_verified());
        let names: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["0002_restore_sh.bin"]);

        // A union: a type and a position.
        let tmp = TempDir::new().unwrap();
        let mut store = build_synthetic_tape("RAWSEL", &data);
        let both = RawSelection {
            positions: vec![0],
            types: vec!["data_slice".into()],
        };
        let report = restore_raw_selected(&mut store, tmp.path(), None, &both).unwrap();
        let got: Vec<(i32, &str)> = report
            .files
            .iter()
            .map(|f| (f.position, f.type_label.as_str()))
            .collect();
        assert_eq!(got, [(0, "id_thunk"), (4, "data_slice")]);
        assert_eq!(
            fs::read(tmp.path().join("0004_data_slice.bin")).unwrap(),
            data
        );
    }

    #[test]
    fn a_selection_naming_nothing_on_the_tape_is_refused_before_dumping() {
        let data = b"slice bytes".to_vec();
        let tmp = TempDir::new().unwrap();
        let mut store = build_synthetic_tape("RAWSEL", &data);
        let err = restore_raw_selected(
            &mut store,
            tmp.path(),
            None,
            &RawSelection {
                positions: vec![99],
                types: vec![],
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no file at position 99"), "{err}");
        assert!(
            fs::read_dir(tmp.path()).unwrap().next().is_none(),
            "nothing dumped"
        );

        let typo = RawSelection {
            positions: vec![],
            types: vec!["restore_script".into()],
        };
        let err = typo.check_types().unwrap_err().to_string();
        assert!(
            err.contains("restore_script") && err.contains("restore_sh"),
            "{err}"
        );
        // The closed set is the front index's own vocabulary.
        for t in RAW_TYPES {
            assert!(
                crate::volume::layout_model::ZoneKind::from_type_label(t).is_some(),
                "{t}"
            );
        }
    }

    #[test]
    fn checksum_mismatch_is_reported_loudly_not_as_success() {
        let data = b"original plaintext bytes for the data slice".to_vec();
        let mut store = build_synthetic_tape("RAW02", &data);
        // Corrupt the on-tape bytes at position 4 after the fact, so the
        // front index's recorded hash no longer matches what gets read back.
        store.files[4] = b"corrupted!! bytes replacing the original slice content".to_vec();
        let tmp = TempDir::new().unwrap();

        let report = restore_raw(&mut store, tmp.path(), None).unwrap();

        assert!(!report.all_verified());
        assert_eq!(report.mismatched_count, 1);
        let slice_result = report
            .files
            .iter()
            .find(|f| f.position == 4)
            .expect("slice entry present");
        assert_eq!(slice_result.verified, Some(false));
        // Kept as forensic evidence, not deleted.
        assert!(slice_result.path.exists());
    }

    /// A store whose read of file `at` hands over `given` bytes and then
    /// fails as a drive's read error does, with no END OF DATA evidence.
    struct FailsPartWay {
        inner: MemStore,
        at: u32,
        given: usize,
    }

    impl Store for FailsPartWay {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            if position != self.at {
                return self.inner.read_file(position, sink);
            }
            let mut whole = Vec::new();
            self.inner.read_file(position, &mut whole)?;
            sink.write_all(&whole[..self.given])?;
            Err(TapectlError::TapeIo(
                "read: Input/output error (os error 5)".to_string(),
            ))
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// DI-10 (#613): a read error part-way through a file leaves nothing
    /// under that file's name, and no cut-short file at all; the damage line
    /// keeps the drive's words, says how much was read and that it was not
    /// kept. Item 347 R8: the dump goes on to the next file (the seal here)
    /// and names the file not dumped. The control: the same tape with no
    /// fault dumps every file under its final name and leaves nothing else.
    #[test]
    fn a_read_error_part_way_through_a_file_keeps_no_cut_short_dump() {
        let data = b"the data slice, long enough to be cut part-way. ".repeat(20);
        let mut store = FailsPartWay {
            inner: build_synthetic_tape("RAWCUT", &data),
            at: 4,
            given: 400,
        };
        let tmp = TempDir::new().unwrap();
        let report = restore_raw(&mut store, tmp.path(), None)
            .unwrap_or_else(|e| panic!("an unreadable file stopped the dump: {e}"));

        assert!(
            !tmp.path().join("0004_data_slice.bin").exists(),
            "a cut-short dump was left under its final name"
        );
        assert_eq!(
            names_in(tmp.path()),
            [
                "0000_id_thunk.bin",
                "0001_system_guide.bin",
                "0002_restore_sh.bin",
                "0003_front_index.bin",
                "0005_seal_marker.bin",
            ],
            "the files read whole are left, the one after the fault included"
        );
        assert_eq!(report.unreadable, [(4, "data_slice".to_string())]);
        assert_eq!(retry_positions(&report).as_deref(), Some("4"));
        let err = ending_lines(&report).join("\n");
        assert!(
            err.contains("DAMAGED: file 4 (data_slice) did not read"),
            "{err}"
        );
        assert!(err.contains("Input/output error"), "{err}");
        assert!(err.contains("after 400 bytes"), "{err}");
        assert!(err.contains("not kept"), "{err}");

        let mut whole = build_synthetic_tape("RAWCUT", &data);
        let tmp = TempDir::new().unwrap();
        let report = restore_raw(&mut whole, tmp.path(), None).unwrap();
        assert!(report.all_verified());
        assert_eq!(
            fs::read(tmp.path().join("0004_data_slice.bin")).unwrap(),
            data
        );
        assert_eq!(
            names_in(tmp.path()),
            [
                "0000_id_thunk.bin",
                "0001_system_guide.bin",
                "0002_restore_sh.bin",
                "0003_front_index.bin",
                "0004_data_slice.bin",
                "0005_seal_marker.bin",
            ]
        );
    }

    /// A destination that will not take the bytes is not a tape file that
    /// did not read (item 347 Q20 rules the latter only): the dump stops on
    /// it, as before, rather than recording the tape DAMAGED and spacing on
    /// through the cartridge onto the same failing disk. `/dev/full` stands
    /// in for a full `--to`: every write to it fails with ENOSPC.
    #[test]
    fn a_destination_that_will_not_take_the_bytes_stops_the_dump() {
        // Past BufWriter's 8 KiB, so the write itself fails, not the flush.
        let data = b"a data slice for a destination that is full. ".repeat(2048);
        let mut store = build_synthetic_tape("RAWFULL", &data);
        let tmp = TempDir::new().unwrap();
        std::os::unix::fs::symlink("/dev/full", tmp.path().join("0004_data_slice.bin.partial"))
            .unwrap();

        let err = match restore_raw(&mut store, tmp.path(), None) {
            Err(e) => e.to_string(),
            Ok(report) => panic!(
                "a destination fault was taken for a tape that did not read: damage {:?}, \
                 unreadable {:?}",
                report.damage, report.unreadable
            ),
        };
        assert!(err.contains("sink write"), "{err}");
        assert!(err.contains("os error 28"), "{err}");
        assert!(err.contains("file 4 (data_slice)"), "{err}");
        assert!(err.contains("not kept"), "{err}");
        assert!(!err.contains("DAMAGED"), "{err}");
        assert_eq!(
            names_in(tmp.path()),
            [
                "0000_id_thunk.bin",
                "0001_system_guide.bin",
                "0002_restore_sh.bin",
                "0003_front_index.bin",
            ],
            "the dump went on past the destination's fault"
        );
    }

    /// The stop above, after an earlier file did not read (item 347 R8):
    /// the stop's error does not claim every file before it is dumped, and
    /// it still names the file not dumped and the `--positions` that tries
    /// it again, which the run's ending would otherwise have said.
    #[test]
    fn a_destination_fault_after_an_unreadable_file_still_names_it() {
        let data = b"a data slice for a destination that is full. ".repeat(2048);
        let mut store = FailsPartWay {
            inner: build_synthetic_tape("RAWFULL2", &data),
            at: 2,
            given: 10,
        };
        let tmp = TempDir::new().unwrap();
        std::os::unix::fs::symlink("/dev/full", tmp.path().join("0004_data_slice.bin.partial"))
            .unwrap();

        let err = restore_raw(&mut store, tmp.path(), None)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("os error 28"), "{err}");
        assert!(!err.contains("the files before it are dumped"), "{err}");
        assert!(
            err.contains("the files before it that read are dumped"),
            "{err}"
        );
        assert!(
            err.contains("DAMAGED: file 2 (restore_sh) did not read"),
            "{err}"
        );
        assert!(err.contains("--positions 2`"), "{err}");
        assert_eq!(
            names_in(tmp.path()),
            [
                "0000_id_thunk.bin",
                "0001_system_guide.bin",
                "0003_front_index.bin",
            ]
        );
    }

    /// What goes wrong at file 4, after file 2 did not read (R11).
    enum AtFile4 {
        /// The read fails, and so does the drive's status asked after it.
        ProbeFails,
        /// The read fails, and the cut-short dump at this path is gone
        /// before the dump removes it.
        PartialGone(std::path::PathBuf),
    }

    /// A tape on which file 2 does not read, and file 4 goes as `then` says.
    struct FaultsAfterAnUnreadableFile {
        inner: MemStore,
        then: AtFile4,
    }

    impl Store for FaultsAfterAnUnreadableFile {
        crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
        fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
            if position == 4 {
                if let AtFile4::PartialGone(partial) = &self.then {
                    fs::remove_file(partial).unwrap();
                }
            }
            if position == 2 || position == 4 {
                return Err(TapectlError::TapeIo(
                    "read: Input/output error (os error 5)".to_string(),
                ));
            }
            self.inner.read_file(position, sink)
        }
        fn eod_at_or_before(&mut self, position: u32) -> Result<bool> {
            if position == 4 && matches!(self.then, AtFile4::ProbeFails) {
                return Err(TapectlError::TapeIo(
                    "MTIOCGET: Input/output error (os error 5)".to_string(),
                ));
            }
            Ok(false)
        }
    }

    /// A stop mid-dump says what the dump found before it (ADR-0012 item
    /// 349 Q32): the DAMAGED line of file 2, which did not read, and the
    /// `--positions` that tries it again.
    fn assert_names_file_2(err: &str) {
        assert!(
            err.contains("DAMAGED: file 2 (restore_sh) did not read"),
            "{err}"
        );
        assert!(err.contains("--positions 2`"), "{err}");
    }

    /// R11: the destination will not make file 4's cut-short dump (a
    /// directory is in its way).
    #[test]
    fn a_dump_that_cannot_make_a_file_after_an_unreadable_one_still_names_it() {
        let data = b"a data slice. ".repeat(64);
        let mut store = FailsPartWay {
            inner: build_synthetic_tape("RAWMK", &data),
            at: 2,
            given: 10,
        };
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("0004_data_slice.bin.partial")).unwrap();
        let err = restore_raw(&mut store, tmp.path(), None)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("Is a directory"), "{err}");
        assert_names_file_2(&err);
    }

    /// R11: file 4 does not read, and its cut-short dump cannot be removed.
    #[test]
    fn a_dump_that_cannot_remove_a_cut_short_file_after_an_unreadable_one_still_names_it() {
        let data = b"a data slice. ".repeat(64);
        let tmp = TempDir::new().unwrap();
        let mut store = FaultsAfterAnUnreadableFile {
            inner: build_synthetic_tape("RAWRM", &data),
            then: AtFile4::PartialGone(tmp.path().join("0004_data_slice.bin.partial")),
        };
        let err = restore_raw(&mut store, tmp.path(), None)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("os error 2"), "{err}");
        assert_names_file_2(&err);
    }

    /// R11: file 4 does not read, and the drive's status asked after it
    /// (is this END OF DATA?) fails too.
    #[test]
    fn a_dump_whose_drive_status_fails_after_an_unreadable_file_still_names_it() {
        let data = b"a data slice. ".repeat(64);
        let mut store = FaultsAfterAnUnreadableFile {
            inner: build_synthetic_tape("RAWEOD", &data),
            then: AtFile4::ProbeFails,
        };
        let tmp = TempDir::new().unwrap();
        let err = restore_raw(&mut store, tmp.path(), None)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("MTIOCGET"), "{err}");
        assert_names_file_2(&err);
    }

    /// ADR-0012 amendment item 15: a tape whose File 0 requires a feature
    /// this tapectl does not know is refused by name before anything is
    /// dumped — and a key it does not know, not required, is ignored.
    #[test]
    fn a_file_0_requiring_an_unknown_feature_is_refused_before_dumping() {
        let data = b"some plaintext".to_vec();
        let mut store = build_synthetic_tape("RAWFC", &data);
        let f0 = String::from_utf8(store.files[0].clone()).unwrap();
        // Every File 0 2.2.0 writes states `requires = ["mlkem768x25519"]`
        // (item 336): the fixture is checked to say so before it is edited.
        assert!(f0.contains("requires = [\"mlkem768x25519\"]"), "{f0}");
        store.files[0] = f0
            .replace(
                "requires = [\"mlkem768x25519\"]",
                "requires = [\"unknown-feature\"]",
            )
            .into_bytes();
        let tmp = TempDir::new().unwrap();
        let err = restore_raw(&mut store, tmp.path(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"unknown-feature\""), "{err}");
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "nothing dumped"
        );

        // Control: an unknown key nobody requires is read past.
        let mut store = build_synthetic_tape("RAWFC", &data);
        store.files[0] = f0
            .replace(
                "requires = [\"mlkem768x25519\"]",
                "requires = [\"mlkem768x25519\"]\nfuture_key = 1",
            )
            .into_bytes();
        let tmp = TempDir::new().unwrap();
        restore_raw(&mut store, tmp.path(), None).unwrap();
    }

    #[test]
    fn wrong_label_refuses_before_dumping_anything() {
        let data = b"some plaintext".to_vec();
        let mut store = build_synthetic_tape("REAL-LABEL", &data);
        let tmp = TempDir::new().unwrap();

        let err = restore_raw(&mut store, tmp.path(), Some("WRONG-LABEL"))
            .expect_err("must refuse on label mismatch");
        let msg = err.to_string();
        assert!(
            msg.contains("REAL-LABEL"),
            "message names the found label: {msg}"
        );
        assert!(
            msg.contains("WRONG-LABEL"),
            "message names the expected label: {msg}"
        );

        // Nothing was dumped: the destination directory must be empty (or
        // not even created).
        let dumped = fs::read_dir(tmp.path()).map(|d| d.count()).unwrap_or(0);
        assert_eq!(dumped, 0, "refusal must happen before any file is written");
    }

    #[test]
    fn public_signature_takes_no_connection() {
        // Compile-time proof, not a runtime assertion: the public entry,
        // `restore_raw_selected`, has no `rusqlite::Connection` parameter
        // anywhere. If a future edit added one, this line would fail to
        // compile, not just fail a test.
        fn _assert_signature(
            store: &mut dyn Store,
            dest: &Path,
            expect_label: Option<&str>,
            selection: &RawSelection,
        ) -> Result<RawRestoreReport> {
            restore_raw_selected(store, dest, expect_label, selection)
        }
    }

    /// #420: `restore raw-volume` of a tape that ended early, on the shared
    /// fixture (`volume::restore::short_tape`): the seal is found first (R1),
    /// nothing after it is read (R3), and the planned files after it are
    /// named as not on the tape.
    mod short_ending {
        use super::*;
        use crate::volume::restore::short_tape::{self, LABEL};

        #[test]
        fn a_raw_dump_of_a_short_tape_stops_at_its_seal_and_names_the_rest() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, Some(k));
            assert!(report.all_verified(), "{:?}", report.files);
            assert_eq!(
                report.files_dumped,
                k as usize + 2,
                "files 0..=K and the seal"
            );
            let last = report.files.last().unwrap();
            assert_eq!(
                (last.position, last.type_label.as_str()),
                ((k + 1) as i32, "seal_marker")
            );
            assert!(dest
                .path()
                .join(format!("{:04}_seal_marker.bin", k + 1))
                .exists());
            assert_eq!(last.verified, None, "a seal's own entry is unverifiable");
            // Every planned file after K is named, the planned seal among
            // them, and none was dumped.
            let planned: Vec<i32> = ((k + 1)..=t.planned_seal).map(|p| p as i32).collect();
            assert_eq!(
                report
                    .not_on_tape
                    .iter()
                    .map(|(p, _)| *p)
                    .collect::<Vec<_>>(),
                planned
            );
            assert_eq!(
                report.not_on_tape.last().unwrap().1,
                "seal_marker",
                "the plan's seal"
            );
            assert!(!dest
                .path()
                .join(format!("{:04}_data_slice.bin", k + 1))
                .exists());
            let text = ending_lines(&report).join("\n");
            assert!(text.contains(&format!("ended after file {k}")), "{text}");
            assert!(text.contains("NOT ON TAPE"), "{text}");
        }

        #[test]
        fn a_position_past_the_end_is_refused_and_one_before_it_is_dumped() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            let dest = TempDir::new().unwrap();
            let past = RawSelection {
                positions: vec![(k + 2) as i32],
                types: Vec::new(),
            };
            let err = restore_raw_selected(&mut t.store, dest.path(), Some(LABEL), &past)
                .unwrap_err()
                .to_string();
            assert!(err.contains("ended early"), "{err}");
            assert!(err.contains("not on it"), "{err}");
            assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);

            // K itself (the cut unit's slice that IS on the tape) dumps and
            // verifies: raw-volume is the keyless dump of what is there.
            let at_k = RawSelection {
                positions: vec![k as i32],
                types: Vec::new(),
            };
            let report =
                restore_raw_selected(&mut t.store, dest.path(), Some(LABEL), &at_k).unwrap();
            assert_eq!(report.files_dumped, 1);
            assert_eq!(report.verified_count, 1);
            assert!(report.not_on_tape.is_empty());

            // A selection that reads no data slice does not look for the end.
            let dest = TempDir::new().unwrap();
            let script = RawSelection {
                positions: Vec::new(),
                types: vec!["restore_sh".to_string()],
            };
            let report =
                restore_raw_selected(&mut t.store, dest.path(), Some(LABEL), &script).unwrap();
            assert_eq!(report.files_dumped, 1);
            assert_eq!(report.ended_after, None);
        }

        /// The control: the same write sealed full dumps every planned file,
        /// as before 1.6.0.
        #[test]
        fn a_raw_dump_of_a_full_tape_is_unchanged() {
            let mut t = short_tape::full_tape();
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, None);
            assert!(report.not_on_tape.is_empty());
            assert_eq!(report.files_dumped, t.planned_seal as usize + 1);
            assert!(report.all_verified());
            assert!(ending_lines(&report).is_empty());
        }

        /// A store whose read of file `at` fails as a drive's read error does
        /// (`TapeDevice::read_file_streaming`'s EIO), with no END OF DATA
        /// evidence: the default `eod_at_or_before`.
        struct FaultAt {
            inner: MemStore,
            at: u32,
        }

        // END OF DATA is the medium's to say (item 347 R8: the dump goes on
        // past the fault, to where the tape ends).
        impl Store for FaultAt {
            crate::delegate_store!(
                inner: capacity,
                execute,
                reposition_for_resume,
                eod_at_or_before
            );
            fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
                if position == self.at {
                    return Err(TapectlError::TapeIo(
                        "read: Input/output error (os error 5)".to_string(),
                    ));
                }
                self.inner.read_file(position, sink)
            }
        }

        /// #490, §5.1 R2: a 1.6.0 tape whose write stopped after file K,
        /// before any seal, ends at END OF DATA. The dump keeps files 0..=K
        /// and names every planned file from K+1 on as not on the tape;
        /// before this it failed at K+1.
        #[test]
        fn a_raw_dump_of_an_unsealed_tape_ends_at_end_of_data() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            t.store.files.truncate(k as usize + 1);
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, None, "no seal to say where");
            assert_eq!(report.end_of_data_at, Some(k as i32 + 1));
            assert_eq!(report.files_dumped, k as usize + 1, "files 0..=K");
            assert!(report.all_verified(), "{:?}", report.files);
            assert_eq!(report.not_on_tape.first().unwrap().0, k as i32 + 1);
            assert_eq!(report.not_on_tape.last().unwrap().0, t.planned_seal as i32);
            assert_eq!(
                std::fs::read_dir(dest.path()).unwrap().count(),
                k as usize + 1,
                "nothing dumped for the file END OF DATA came at"
            );
            let text = ending_lines(&report).join("\n");
            assert!(
                text.contains(&format!("END OF DATA at file {}", k + 1)),
                "{text}"
            );
            assert!(text.contains("NOT ON TAPE"), "{text}");

            // A read that fails without END OF DATA is an unreadable file,
            // never the tape's end: recorded, and the dump goes on to the
            // next (item 347 R8), where END OF DATA is.
            let mut t = short_tape::short_tape();
            t.store.files.truncate(k as usize + 1);
            let mut faulty = FaultAt {
                inner: t.store,
                at: k,
            };
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut faulty, dest.path(), Some(LABEL))
                .unwrap_or_else(|e| panic!("an unreadable file stopped the dump: {e}"));
            assert_eq!(
                report
                    .unreadable
                    .iter()
                    .map(|(p, _)| *p)
                    .collect::<Vec<_>>(),
                [k as i32],
                "file K did not read"
            );
            assert_eq!(
                report.end_of_data_at,
                Some(k as i32 + 1),
                "not the tape's end"
            );
            assert_eq!(report.files_dumped, k as usize, "files 0..K, not K");
            let text = ending_lines(&report).join("\n");
            assert!(text.contains("Input/output error"), "{text}");
        }
    }

    /// RAW-1 (ADR-0012 item 341): a damaged File 0 or front index stopped
    /// `restore raw-volume` before it dumped anything, where restore, verify,
    /// `read-slices` and RESTORE.sh all read on. The dump goes on now, and
    /// says what it could not read.
    mod damaged {
        use super::*;

        /// A store whose reads of the files in `fail` fail as a drive's read
        /// error does, and which records every position read.
        struct Failing {
            inner: MemStore,
            fail: Vec<u32>,
            reads: Vec<u32>,
        }

        impl Store for Failing {
            crate::delegate_store!(inner: capacity, execute, reposition_for_resume);
            fn read_file(&mut self, position: u32, sink: &mut dyn Write) -> Result<u64> {
                self.reads.push(position);
                if self.fail.contains(&position) {
                    return Err(TapectlError::TapeIo(
                        "read: Input/output error (os error 5)".to_string(),
                    ));
                }
                self.inner.read_file(position, sink)
            }
        }

        const DAMAGED_FILE_0: &[u8] = b"[volume]\nlabel = \n!! damaged !!\n";
        const DAMAGED_FRONT_INDEX: &[u8] = b"!! not a front index !!\n";

        fn names(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        #[test]
        fn a_damaged_file_0_dumps_by_the_front_index_and_says_so() {
            let data = b"the slice of a tape whose File 0 is damaged".to_vec();
            let mut store = build_synthetic_tape("RAWDMG", &data);
            store.files[0] = DAMAGED_FILE_0.to_vec();
            let tmp = TempDir::new().unwrap();
            let report = restore_raw(&mut store, tmp.path(), Some("RAWDMG"))
                .unwrap_or_else(|e| panic!("a damaged File 0 stopped the dump: {e}"));
            assert_eq!(report.files_dumped, 6, "{:?}", report.files);
            // File 3 carries File 0's hash: the damaged File 0 is the one
            // mismatch, every other file verifies.
            assert_eq!(
                report
                    .files
                    .iter()
                    .filter(|f| f.verified == Some(false))
                    .map(|f| f.position)
                    .collect::<Vec<_>>(),
                [0],
                "{:?}",
                report.files
            );
            assert_eq!(
                fs::read(tmp.path().join("0004_data_slice.bin")).unwrap(),
                data
            );
            assert_eq!(report.label, "RAWDMG", "the front index names it");
            let text = ending_lines(&report).join("\n");
            assert!(text.contains("File 0 (the ID thunk) is damaged"), "{text}");

            // The wrong-tape guard still holds, by the front index's label.
            let mut store = build_synthetic_tape("RAWDMG", &data);
            store.files[0] = DAMAGED_FILE_0.to_vec();
            let tmp = TempDir::new().unwrap();
            let err = restore_raw(&mut store, tmp.path(), Some("OTHER"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("wrong tape"), "{err}");
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);

            // A File 0 that does not read at all: every other file dumps.
            let mut store = Failing {
                inner: build_synthetic_tape("RAWDMG", &data),
                fail: vec![0],
                reads: Vec::new(),
            };
            let tmp = TempDir::new().unwrap();
            let report = restore_raw(&mut store, tmp.path(), None)
                .unwrap_or_else(|e| panic!("an unreadable File 0 stopped the dump: {e}"));
            assert_eq!(
                names(tmp.path()),
                [
                    "0001_system_guide.bin",
                    "0002_restore_sh.bin",
                    "0003_front_index.bin",
                    "0004_data_slice.bin",
                    "0005_seal_marker.bin",
                ]
            );
            assert!(report.all_verified(), "{:?}", report.files);
            assert_eq!(report.unreadable, [(0, "id_thunk".to_string())]);
            let text = ending_lines(&report).join("\n");
            assert!(
                text.contains("File 0 (the ID thunk) did not read"),
                "{text}"
            );
        }

        #[test]
        fn a_damaged_front_index_dumps_by_the_seals_copy_and_says_so() {
            use crate::volume::restore::short_tape::{self, LABEL};
            // A tape the write path wrote and sealed: its seal's copy of the
            // front index is whole, File 3's own size and hash in it.
            let mut t = short_tape::full_tape();
            let planned = t.planned_seal as usize;
            t.store.files[3] = DAMAGED_FRONT_INDEX.to_vec();
            let tmp = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, tmp.path(), Some(LABEL))
                .unwrap_or_else(|e| panic!("a damaged front index stopped the dump: {e}"));
            assert_eq!(report.files_dumped, planned + 1, "{:?}", report.files);
            assert_eq!(
                report.mismatched_count, 1,
                "only File 3, the damaged one: {:?}",
                report.files
            );
            assert_eq!(
                report
                    .files
                    .iter()
                    .filter(|f| f.verified == Some(false))
                    .map(|f| f.position)
                    .collect::<Vec<_>>(),
                [3]
            );
            let text = ending_lines(&report).join("\n");
            assert!(text.contains("the front index (file 3)"), "{text}");
            assert!(
                text.contains("the seal marker's own copy of the front index"),
                "{text}"
            );

            let data = b"the slice of a tape whose front index is damaged".to_vec();
            // `--only restore_sh` needs neither File 3 nor the seal: RESTORE.sh
            // is file 2 by format. The seal is made unreadable to show it is
            // never read.
            let mut damaged = build_synthetic_tape("RAWFI", &data);
            damaged.files[3] = DAMAGED_FRONT_INDEX.to_vec();
            let mut store = Failing {
                inner: damaged,
                fail: vec![5],
                reads: Vec::new(),
            };
            let tmp = TempDir::new().unwrap();
            let script = RawSelection {
                positions: Vec::new(),
                types: vec!["restore_sh".into()],
            };
            let report = restore_raw_selected(&mut store, tmp.path(), None, &script)
                .unwrap_or_else(|e| panic!("--only restore_sh needed File 3: {e}"));
            assert_eq!(names(tmp.path()), ["0002_restore_sh.bin"]);
            assert!(fs::read(tmp.path().join("0002_restore_sh.bin"))
                .unwrap()
                .starts_with(b"restore-sh"));
            assert!(!store.reads.contains(&5), "{:?}", store.reads);
            assert_eq!(report.files_dumped, 1);

            // File 0 and the front index both damaged: a whole dump has no
            // list of the files to go by, and says what still dumps.
            let mut store = build_synthetic_tape("RAWFI", &data);
            store.files[0] = DAMAGED_FILE_0.to_vec();
            store.files[3] = DAMAGED_FRONT_INDEX.to_vec();
            let tmp = TempDir::new().unwrap();
            let err = restore_raw(&mut store, tmp.path(), None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("--only restore_sh"), "{err}");
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        }
    }

    /// Item 347 R3: a front index that parses but is not consistent (an
    /// entry gone, so its positions have a gap) is no plan, as RESTORE.sh's
    /// rung 1 holds it: the dump goes by the seal marker's own copy, says
    /// why, and reads the file File 3 left out.
    #[test]
    fn an_inconsistent_front_index_dumps_by_the_seals_copy_and_says_so() {
        use crate::volume::restore::short_tape::{self, LABEL};
        let mut t = short_tape::full_tape();
        let planned = t.planned_seal as usize;
        let first_slice = tape_map::read_front_index(&mut t.store, FRONT_INDEX_POSITION)
            .into_result()
            .unwrap()
            .doc
            .files
            .iter()
            .find(|e| e.type_label == "data_slice")
            .unwrap()
            .position;
        t.store.files[FRONT_INDEX_POSITION as usize] =
            tape_map::tests::front_index_without_entry(&mut t, first_slice);
        let tmp = TempDir::new().unwrap();
        let report = restore_raw(&mut t.store, tmp.path(), Some(LABEL))
            .unwrap_or_else(|e| panic!("an inconsistent front index stopped the dump: {e}"));
        assert_eq!(report.files_dumped, planned + 1, "{:?}", report.files);
        assert!(
            report.files.iter().any(|f| f.position == first_slice),
            "the file File 3 left out is dumped: {:?}",
            report.files
        );
        let text = ending_lines(&report).join("\n");
        assert!(
            text.contains("DAMAGED: the front index (file 3) is not consistent"),
            "{text}"
        );
        assert!(
            text.contains("the seal marker's own copy of the front index"),
            "{text}"
        );
    }

    /// #644 (ADR-0012 item 344): `restore raw-volume` judges a tape's seal as
    /// `catalog rebuild` does, through the tape map: at both planned
    /// positions when File 0 and File 3 disagree (DI-7), by rule 6 in the
    /// seal's-copy fallback, and held to this tape's label.
    mod seal_judgement {
        use super::*;
        use crate::volume::restore::short_tape::{self, ShortTape, LABEL};

        /// File `position`'s text with the first `from` replaced by `to`,
        /// written back without its block padding.
        fn edit(t: &mut ShortTape, position: u32, from: &str, to: &str) {
            let text = String::from_utf8_lossy(format::without_nul_padding(
                &t.store.files[position as usize],
            ))
            .into_owned();
            let edited = text.replacen(from, to, 1);
            assert_ne!(edited, text, "premise: {from:?} is in file {position}");
            t.store.files[position as usize] = edited.into_bytes();
        }

        /// The positions of the dumped files whose hash did not match.
        fn mismatched(report: &RawRestoreReport) -> Vec<i32> {
            report
                .files
                .iter()
                .filter(|f| f.verified == Some(false))
                .map(|f| f.position)
                .collect()
        }

        /// File 0's `[layout] seal_marker` pointer set to `to`.
        fn set_file0_seal_pointer(t: &mut ShortTape, to: u32) {
            let planned = t.planned_seal;
            edit(
                t,
                0,
                &format!("\nseal_marker = {planned}\n"),
                &format!("\nseal_marker = {to}\n"),
            );
        }

        /// Item 1 (DI-7): a File 0 whose seal pointer is damaged no longer
        /// decides where raw thinks the tape ends. A raised pointer made the
        /// last file of a full tape read as a short seal; a lowered one made a
        /// short tape read as unsealed, and the dump read past its end. The
        /// seal is found where File 3 plans it, and the dump says so.
        #[test]
        fn a_damaged_file_0_seal_pointer_is_read_by_the_front_index_plan() {
            // Raised, on a full tape.
            let mut t = short_tape::full_tape();
            let m = t.planned_seal;
            set_file0_seal_pointer(&mut t, m + 10);
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, None, "a full seal: {report:?}");
            assert!(report.not_on_tape.is_empty(), "{:?}", report.not_on_tape);
            assert_eq!(report.files_dumped, m as usize + 1);
            assert_eq!(mismatched(&report), [0], "only File 0, the edited one");
            let text = ending_lines(&report).join("\n");
            assert!(
                text.contains(&format!(
                    "File 0 says the seal marker is file {}, and none seals the tape there; \
                     the front index (file 3) plans it at file {m}",
                    m + 10
                )),
                "{text}"
            );

            // Lowered, on a short tape.
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            set_file0_seal_pointer(&mut t, 4);
            assert!(k + 1 > 4, "premise: the seal is past file 4");
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, Some(k), "{report:?}");
            assert_eq!(report.end_of_data_at, None);
            assert_eq!(mismatched(&report), [0], "only File 0, the edited one");
            let text = ending_lines(&report).join("\n");
            assert!(
                text.contains(&format!(
                    "File 0 says the seal marker is file 4, and none seals the tape there; \
                     the front index (file 3) plans it at file {}",
                    t.planned_seal
                )),
                "{text}"
            );
            assert!(text.contains(&format!("ended after file {k}")), "{text}");
        }

        /// Item 1's control: on a sound tape the two plans agree, and nothing
        /// is said of a pointer.
        #[test]
        fn a_sound_file_0_seal_pointer_says_nothing() {
            let mut t = short_tape::short_tape();
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert!(report.damage.is_empty(), "{:?}", report.damage);
        }

        /// Item 3: a seal that names another volume is not this tape's, as
        /// `catalog rebuild` holds it (`tape_map::judge_seal_by_both_plans`).
        /// Where the front index reads, a short tape whose seal names another
        /// volume dumps as one with no seal this tapectl accepts (R2), to the
        /// drive's END OF DATA, rather than as that seal says.
        #[test]
        fn a_seal_that_names_another_volume_does_not_end_this_tape() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            edit(
                &mut t,
                k + 1,
                &format!("volume = \"{LABEL}\""),
                "volume = \"OTHER01\"",
            );
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, None, "{report:?}");
            assert_eq!(report.end_of_data_at, Some(k as i32 + 2), "{report:?}");
        }

        /// Item 2: when File 3 does not read, the seal's own copy of the plan
        /// is taken only from a seal rule 6 accepts (`tape_map::accepts`). One
        /// before the planned position that does not count the medium is no
        /// short seal, and gives no plan.
        #[test]
        fn the_seals_copy_is_taken_only_from_a_seal_rule_6_accepts() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            // The seal moved one file on: it states file_count = K+2 at
            // position K+2, so it seals no tape ending there.
            let seal = t.store.files[k as usize + 1].clone();
            t.store.files.truncate(k as usize + 1);
            t.store.syncs.truncate(k as usize + 1);
            t.store.files.push(seal);
            t.store.files.insert(4, b"stand-in".to_vec());
            t.store.syncs.push(false);
            t.store.syncs.push(false);
            assert!(k + 2 < t.planned_seal, "the seal stays before the plan");
            t.store.files[3] = b"!! not a front index !!\n".to_vec();
            let dest = TempDir::new().unwrap();
            let err = restore_raw(&mut t.store, dest.path(), Some(LABEL))
                .expect_err("a seal rule 6 does not accept gave the plan")
                .to_string();
            assert!(err.contains("no list of this tape's files"), "{err}");
            assert!(err.contains("so it is no short seal"), "{err}");
            assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
        }

        /// Item 3, where File 3 does not read: the seal's own copy of the
        /// plan is not taken from a seal that names another volume than File
        /// 0 does, in the map's words (`judge_seal_by_both_plans`).
        #[test]
        fn another_volumes_seal_gives_no_plan() {
            let mut t = short_tape::full_tape();
            let m = t.planned_seal;
            edit(
                &mut t,
                m,
                &format!("volume = \"{LABEL}\""),
                "volume = \"OTHER01\"",
            );
            t.store.files[3] = b"!! not a front index !!\n".to_vec();
            let dest = TempDir::new().unwrap();
            let err = restore_raw(&mut t.store, dest.path(), None)
                .expect_err("another volume's seal gave the plan")
                .to_string();
            assert!(err.contains("no list of this tape's files"), "{err}");
            assert!(
                err.contains(&format!(
                    "the seal marker at file {m} names volume \"OTHER01\", not this tape's \
                     \"{LABEL}\""
                )),
                "{err}"
            );
            assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
        }

        /// Q54 (ADR-0012 item 352), R12: File 0 gives no usable pointer to
        /// the seal marker and File 3 parses but is not consistent: the seal
        /// is planned from File 3's `seal_marker` entry, as erase does, held
        /// to rule 6 and the label, and the dump says so.
        #[test]
        fn an_inconsistent_front_index_plans_the_seal_when_file_0_gives_no_pointer() {
            fn drop_a_slice_entry(t: &mut ShortTape) {
                let first_slice = tape_map::read_front_index(&mut t.store, FRONT_INDEX_POSITION)
                    .into_result()
                    .unwrap()
                    .doc
                    .files
                    .iter()
                    .find(|e| e.type_label == "data_slice")
                    .unwrap()
                    .position;
                t.store.files[FRONT_INDEX_POSITION as usize] =
                    tape_map::tests::front_index_without_entry(t, first_slice);
            }
            // A damaged `[layout]` pointer, File 0's label and uuid whole.
            let mut t = short_tape::full_tape();
            let m = t.planned_seal;
            drop_a_slice_entry(&mut t);
            edit(
                &mut t,
                0,
                &format!("\nseal_marker = {m}\n"),
                "\nseal_marker = 9x\n",
            );
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL))
                .unwrap_or_else(|e| panic!("File 3's seal plan was not used: {e}"));
            assert_eq!(report.files_dumped, m as usize + 1, "{:?}", report.files);
            let text = ending_lines(&report).join("\n");
            assert!(
                text.contains(&format!(
                    "the seal marker was found by the front index's (file 3) plan, at file {m}"
                )),
                "{text}"
            );

            // File 0 that does not read at all: the same plan, the seal's
            // label the tape's.
            let mut t = short_tape::full_tape();
            drop_a_slice_entry(&mut t);
            t.store.files[0] = b"[volume]\nlabel = \n!! damaged !!\n".to_vec();
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), None)
                .unwrap_or_else(|e| panic!("File 3's seal plan was not used: {e}"));
            assert_eq!(report.files_dumped, m as usize + 1, "{:?}", report.files);
            assert_eq!(report.label, LABEL);

            // Held to File 0's label: another volume's seal there gives no
            // plan.
            let mut t = short_tape::full_tape();
            drop_a_slice_entry(&mut t);
            edit(
                &mut t,
                0,
                &format!("\nseal_marker = {m}\n"),
                "\nseal_marker = -1\n",
            );
            edit(
                &mut t,
                m,
                &format!("volume = \"{LABEL}\""),
                "volume = \"OTHER01\"",
            );
            let dest = TempDir::new().unwrap();
            let err = restore_raw(&mut t.store, dest.path(), None)
                .expect_err("another volume's seal gave the plan")
                .to_string();
            assert!(
                err.contains(&format!(
                    "the seal marker at file {m} names volume \"OTHER01\", not this tape's \"{LABEL}\""
                )),
                "{err}"
            );
        }

        /// Q54 (item 352), R16: a dump by the seal's own copy of a short
        /// seal says the tape ended early; a full seal's does not.
        #[test]
        fn a_dump_by_the_seals_copy_of_a_short_seal_says_the_tape_ended_early() {
            let mut t = short_tape::short_tape();
            let k = t.ended_after;
            t.store.files[3] = b"!! not a front index !!\n".to_vec();
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, Some(k), "{report:?}");
            let text = ending_lines(&report).join("\n");
            assert!(text.contains("the tape ended early"), "{text}");
            assert!(text.contains(&format!("ended after file {k}")), "{text}");

            // Control: a full seal's own copy ends nothing early.
            let mut t = short_tape::full_tape();
            t.store.files[3] = b"!! not a front index !!\n".to_vec();
            let dest = TempDir::new().unwrap();
            let report = restore_raw(&mut t.store, dest.path(), Some(LABEL)).unwrap();
            assert_eq!(report.ended_after, None, "{report:?}");
            assert!(!ending_lines(&report).join("\n").contains("ended early"));
        }
    }
}
