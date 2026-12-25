use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use tracing::{info, warn};

use crate::config::{Config, TapectlPaths};
use crate::crypto::identity::AnyIdentity;
use crate::crypto::keys;
use crate::db::{queries, stage_files, stage_ids};
use crate::error::{Result, TapectlError};
use crate::idmap::IdRow;
use crate::progress;
use crate::staging::pack::Algorithm;
use crate::store::Store;
use crate::tape::contact::{self, ContactSite, Operation};
use crate::tape::contact_runner::{Ending, Follow, OpenContact, Plain, Timings};
use crate::volume::filetable::{self, Kind};
use crate::volume::restore_record::{self, RestoreRecord, TarReport};

mod decode;
mod fill;
mod full;
pub(crate) use full::{set_root, units_command};
// Folders opened to their owner while a restore writes into them (review 15
// B4a-2).
mod opened;
mod reader;
mod request;
#[cfg(test)]
pub(crate) mod short_tape;
mod span;
mod supply;
pub use request::{RestoreDrive, RestoreRequest, RestoreSetRequest, UnitSet};
#[cfg(test)]
use supply::FixedBay;
pub use supply::Substitution;
use supply::{Bay, Supply};

/// What a restore through `restore unit`'s one drive path is FOR — the whole
/// unit, or one file out of it (issue #306).
///
/// `restore file` reaches the drive through the same seam as `restore unit`
/// (one contact, one health reading, `Operation::RestoreUnit`), and the
/// `restores` row it writes says `kind = 'file'`. Carrying the target through
/// the seam, rather than having `restore file` copy the one entry out
/// AFTER the seam returns, puts the placing of that entry INSIDE the
/// recorded span: a "file not found in restored unit" is then a `failed`
/// row, not an `ok` row beside a non-zero exit.
#[derive(Debug, Clone, Copy)]
pub enum RestoreTarget<'a> {
    /// The whole unit, extracted straight into `dest_dir`.
    Unit { dest_dir: &'a str },
    /// One entry: tar extracts just it (and a hard link's target) into the
    /// scratch directory (issue #406; it used to be the whole unit, in
    /// $TMPDIR), and it is then placed into `dest_dir`, the directory the
    /// operator named.
    File {
        /// In the escaped form of §1.5 (ADR-0012 item 297): the file table's
        /// own spelling of the path, so a lookup compares text and a name
        /// that is not UTF-8 is carried by its bytes.
        file_path: &'a str,
        dest_dir: &'a str,
    },
}

impl<'a> RestoreTarget<'a> {
    /// The directory the operator named — what `restores.destination`
    /// records and what the report prints.
    fn destination(&self) -> &'a str {
        match *self {
            RestoreTarget::Unit { dest_dir } | RestoreTarget::File { dest_dir, .. } => dest_dir,
        }
    }

    fn file_path(&self) -> Option<&'a str> {
        match *self {
            RestoreTarget::Unit { .. } => None,
            RestoreTarget::File { file_path, .. } => Some(file_path),
        }
    }

    /// `restores.kind`.
    fn kind(&self) -> &'static str {
        match self {
            RestoreTarget::Unit { .. } => restore_record::KIND_UNIT,
            RestoreTarget::File { .. } => restore_record::KIND_FILE,
        }
    }
}

/// How `restore unit` and `restore file` may use the disk (issue #406) —
/// their `--overwrite` and `--no-space-check` flags, and `restore file`'s
/// `--scratch`.
#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    /// Where `restore file`'s `.tapectl-restore-tmp` directory is made: the
    /// one file is extracted there and then placed. `None`: inside the
    /// destination. A restore of a unit puts nothing there: the members go
    /// to tar as they are read, and no slice is ever written to disk.
    /// Never `$TMPDIR` — a system temp directory is often RAM or the small
    /// root filesystem.
    pub scratch: Option<PathBuf>,
    /// Restore into a destination that already holds files: `restore unit`
    /// replaces any that collide (`tar --overwrite`), `restore file`
    /// replaces the one file. Without it either refuses before the tape is
    /// touched.
    pub overwrite: bool,
    /// Skip the free-space check, for a filesystem that holds more than
    /// `statvfs` reports (a compressed or thin-provisioned one) — the same
    /// escape RESTORE.sh's `--no-space-check` is.
    pub no_space_check: bool,
    /// Do not hash every restored file on disk once tar has ended (D16,
    /// `--no-file-check`). Every member is still hashed as it is fed; the
    /// check on disk costs one more read of what was restored, and is
    /// RESTORE.sh's too (invariant 6).
    pub no_file_check: bool,
    /// Identity files given with `--key` (ADR-0012 2026-10-19 item 107),
    /// read before the drive was opened. They are used for decryption in
    /// this restore only and ADD to the home's own keys: never copied into
    /// the home, never registered as the operator's or the escrow's
    /// identity, never logged (`KeyFile`'s `Debug` shows a path only).
    pub keys: Vec<keys::KeyFile>,
}

/// What tapectl's restore holds in memory at once for slices of `slice_bytes`
/// (#571, ADR-0012 item 298): one whole slice's plaintext, and, when the
/// staging is compressed, its frame beside it, so about twice that. Each
/// buffer is allocated at its exact size, so this is the figure, not a
/// bound that doubling could double again.
pub fn restore_memory_figure(slice_bytes: u64, compressed: bool) -> u64 {
    if compressed {
        slice_bytes.saturating_mul(2)
    } else {
        slice_bytes
    }
}

/// The warning for a restore of slices of `slice_bytes` (compressed or not)
/// when `available` bytes of memory (`MemAvailable`) are less than the
/// figure ([`restore_memory_figure`]); `None` when it fits, or when the host
/// does not say what is available. Advisory: it is text, and refuses
/// nothing. Pure, so that what it decides never depends on the host a test
/// runs on: the callers read the memory once and pass it in.
pub fn restore_memory_warning(
    slice_bytes: u64,
    compressed: bool,
    available: Option<u64>,
) -> Option<String> {
    let available = available?;
    let figure = restore_memory_figure(slice_bytes, compressed);
    if figure <= available {
        return None;
    }
    let size = |b: u64| crate::util::format_bytes_binary(i64::try_from(b).unwrap_or(i64::MAX));
    let what = if compressed {
        "one whole slice and its compressed frame beside it"
    } else {
        "one whole slice"
    };
    Some(format!(
        "warning: a restore of slices of {} holds up to {} in memory at once ({what}), and only \
         {} is available (MemAvailable): it may be killed for memory or slow to a crawl in \
         swap; free memory first, or restore on a host with more. `slice_size` sets this for \
         new stagings",
        size(slice_bytes),
        size(figure),
        size(available),
    ))
}

/// The scratch directory's name, inside the destination or `--scratch`. Only
/// `restore file` makes one: it extracts the one file there, then places it.
pub(crate) const SCRATCH_NAME: &str = ".tapectl-restore-tmp";

/// Where `restore file` extracts its file (issue #406):
/// [`SCRATCH_NAME`] inside `--scratch DIR` when given, else inside the
/// destination — never `$TMPDIR`. The directory is the restore's own: it is
/// refused if it already exists, and removed when the restore ends.
pub(crate) fn scratch_dir(destination: &Path, scratch: Option<&Path>) -> PathBuf {
    scratch.unwrap_or(destination).join(SCRATCH_NAME)
}

/// What the contacted half of a restore measured on the way, whether or not
/// it got to the end — the figures the `restores` row records (issue #306).
///
/// Filled in as the restore proceeds and read by the seam after the
/// contact closes, so a restore that failed after three slices still says
/// three, and one that failed inside tar still carries tar's report.
#[derive(Debug, Default)]
struct RestoreTrace {
    /// Slices decrypted off the tape so far.
    slices_read: i64,
    /// Their plaintext byte total, as measured through the hashing writer.
    bytes_decrypted: i64,
    /// What the last tar run did, whenever tar ran.
    tar: Option<TarReport>,
    /// `tar --version`'s first line, read once tar has run; `None` if it
    /// could not be.
    tar_version: Option<String>,
    /// Members restored (fed and standing after every check).
    files_restored: Option<i64>,
    /// tar's own complaints, repeated for the operator (invariant 6: tar's
    /// exit status is never the verdict, but what it said is not dropped).
    tar_said: Vec<String>,
    /// [`RestoreTarget::File`] only: the one entry was placed.
    placed: bool,
    /// Files that came back damaged or missing and were filled from another
    /// copy of the same version: the path, and the volume and check.
    filled: Vec<(String, String)>,
    /// The restore ended because its destination filled (review 14 C1): a
    /// set stops there and says the way on with its own command (C2).
    dest_full: Option<full::DestFull>,
}

/// Removes the restore scratch directory when it goes out of scope, on every
/// path out of [`restore`] — success, `?`, panic (issue #102).
///
/// The scratch directory holds **decrypted** plaintext: the one file `restore
/// file` extracts before it places it, and what a repair from another copy
/// reads. Cleanup that lived at the end of the happy path only would leave
/// that plaintext sitting in the destination directory the operator chose,
/// with nothing said about it, after any failure between creating the
/// directory and finishing the restore — a checksum mismatch, a full disk, a
/// missing key, a tape read error. Everywhere else in this tool plaintext
/// exists only transiently inside staging; this is the one place it could be
/// left behind outside it, and it would be on the failure path.
///
/// The directory deliberately lives *under the destination* (or under
/// `--scratch DIR`, [`scratch_dir`]) rather than in `std::env::temp_dir()`:
/// a system temp dir on a small tmpfs (or the small root filesystem) is the
/// wrong home for a file that may be hundreds of gigabytes. That is why this
/// is a hand-written guard and not `tempfile::tempdir()`.
///
/// A guard runs only if the process does: a SIGKILL or a power loss leaves
/// the directory behind. So the next restore refuses to start while it
/// exists, naming it ([`preflight`]).
///
/// A removal failure is reported at `warn!` naming the path, never swallowed
/// and never escalated: the operator needs to know plaintext remains, but a
/// cleanup error must not mask the original failure that triggered it — and
/// `Drop` cannot return one anyway.
struct RestoreScratch(PathBuf);

impl Drop for RestoreScratch {
    fn drop(&mut self) {
        if !self.0.exists() {
            return;
        }
        // A folder a repair built with a mode that forbids writing (0555)
        // cannot be emptied: give each folder under the directory its
        // owner's bits back, then remove it (the directory may be inside the
        // destination, ADR-0012 item 304, and is never left behind).
        let mut result = fs::remove_dir_all(&self.0);
        if result.is_err() {
            make_removable(&self.0);
            result = fs::remove_dir_all(&self.0);
        }
        if let Err(e) = result {
            warn!(
                path = %self.0.display(),
                error = %e,
                "could not remove the restore scratch directory — it may still \
                 contain DECRYPTED archive slices; remove it by hand",
            );
        }
    }
}

/// Give `dir` and every folder under it the owner's read, write and search
/// bits, so [`fs::remove_dir_all`] can empty it. A symbolic link is not
/// followed.
fn make_removable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ = fs::set_permissions(
        dir,
        fs::Permissions::from_mode(meta.permissions().mode() | 0o700),
    );
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            make_removable(&entry.path());
        }
    }
}

/// `restore unit` and `restore file`: the whole of a unit, or one file out of
/// it, from the volume `req.from` names or, with none, from the tape that is
/// loaded (issue #435), through `drive`.
///
/// A dry run with no volume named opens no drive, so it cannot read which
/// tape is loaded: it previews from the one volume this catalog has holding
/// the unit ([`sole_holder`], ADR-0012 item 220), and names it; several are
/// refused, listed, for `--from` to pick one.
///
/// `restore file` takes the same drive path as `restore unit`, so it is one
/// contact and one reading, never two: tar extracts the one entry into the
/// restore's scratch directory and it is placed into its directory inside
/// the same recorded span ([`RestoreTarget::File`], issue #306). It used to
/// extract the WHOLE unit into a `tempfile` directory in $TMPDIR (issue
/// #406).
///
/// Per-slice tape access goes through `Store::read_file` via `read_slice`
/// (the read seam, issue #85), not a bespoke `TapeDevice` call.
pub fn restore(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RestoreRequest<'_>,
    drive: RestoreDrive<'_>,
) -> Result<RestoreReport> {
    let only_holder = match (req.from, req.dry_run) {
        (None, true) => {
            let label = sole_holder(conn, req.unit, req.version)?;
            eprintln!(
                "no --from given: previewing from {label}, the one volume this catalog has \
                 holding \"{}\"",
                req.unit
            );
            Some(label)
        }
        _ => None,
    };
    match only_holder.as_deref().or(req.from) {
        Some(volume_label) => restore_through_drive(conn, paths, config, req, volume_label, drive),
        None => drive.reach(conn, config, Operation::RestoreUnit, |bay, site| {
            restore_unit_from_loaded_bay(conn, paths, config, req, bay, site)
        }),
    }
}

/// [`restore`]'s one path to the drive for a named volume, `restore unit`'s
/// and `restore file`'s alike: resolve the version, run the [`preflight`]
/// that may refuse with no tape contact, then reach the drive
/// ([`RestoreDrive::reach`]: the two MAM reads, the store) and hand off to the
/// store seam with the [`RestoreTarget`] that says which of the two this is.
fn restore_through_drive(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RestoreRequest<'_>,
    volume_label: &str,
    drive: RestoreDrive<'_>,
) -> Result<RestoreReport> {
    let (unit_name, target, options) = (req.unit, req.target, &req.options);
    let (selection, plan) =
        plan_before_tape(conn, unit_name, volume_label, target, options, req.version)?;

    if req.dry_run {
        return Ok(RestoreReport {
            unit_name: unit_name.to_string(),
            volume_label: volume_label.to_string(),
            version: selection.version,
            slices: plan.positions.len(),
            destination: target.destination().to_string(),
            dry_run: true,
            success: true,
            substitutions: Vec::new(),
            filled: Vec::new(),
            id_map: id_map_of(conn, plan.stage_set_id),
            tar_said: Vec::new(),
            left_out_slices: plan.unheld.keys().copied().collect(),
            left_out: plan.unheld.values().next().cloned(),
        });
    }

    drive.reach(conn, config, Operation::RestoreUnit, |bay, site| {
        restore_unit_from_bay(
            conn,
            paths,
            config,
            unit_name,
            volume_label,
            selection.version,
            target,
            options,
            bay,
            site,
        )
    })
}

/// Everything a `restore unit` / `restore file` settles from the catalog
/// before the tape is read: the unit and its tenant, the one snapshot
/// version's slices on the volume, the stream-or-spool plan and the
/// preflight that may refuse. [`restore_through_drive`] runs it before the
/// drive opens; the loaded-tape path ([`restore_unit_from_loaded_store`])
/// cannot know the volume until it has read File 0, so it runs the same
/// code right after.
fn plan_before_tape(
    conn: &Connection,
    unit_name: &str,
    volume_label: &str,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    version: Option<i64>,
) -> Result<(RestoreSelection, RestorePlan)> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Validated here as well as in `restore_unit_from_store`, so a dry run —
    // which never reaches the store half — still refuses a unit whose tenant
    // has gone.
    queries::get_tenant_by_id(conn, unit.tenant_id)?
        .ok_or_else(|| TapectlError::Other("tenant not found".into()))?;

    // Exactly one snapshot version's slices on this volume (issue #315) —
    // resolved before the drive is touched, so a `--version` the volume does
    // not carry is refused with no tape I/O, and a dry run counts only the
    // selected version's slices.
    let selection = select_write_positions(conn, unit_name, volume_label, version)?;

    // Issue #406: everything that can be refused without the tape is refused
    // here, before the first contact — a typo in `--file`, a destination
    // that is not empty, a leftover scratch directory, a disk too small.
    // Each of these used to surface only after every slice was read (~5 h
    // for a large unit), or never. A dry run takes the same checks, so a
    // dry run that says "would restore" means it.
    let scratch = scratch_dir(Path::new(target.destination()), options.scratch.as_deref());
    preflight_checks(target, &scratch, options)?;
    // The file table decides which members, and so which slices, this
    // restore reads: decided here, so the space check asks for what this
    // restore will actually write.
    let plan = plan_restore(conn, &selection, target)?;
    if options.no_space_check {
        info!("disk space not checked (--no-space-check)");
    } else {
        check_restore_space(Path::new(target.destination()), &scratch, &plan)?;
    }
    Ok((selection, plan))
}

/// The loaded-tape restore, minus the drive: read File 0 ONCE off `store`,
/// find the volume in the catalog, then run the checks a named volume runs
/// before the tape ([`plan_before_tape`]) and restore through
/// [`restore_unit_in_contact`] on a store that already holds that File 0 —
/// its contact check finds it where it looks and reads nothing again.
///
/// The order a named volume has — every catalog refusal before the drive
/// opens (#406) — cannot hold here: the catalog questions are about a
/// volume, and the tape is what names it. So the drive is open and File 0
/// read first, then the same refusals, and still no slice is read, no
/// scratch directory made and no key loaded before them.
///
/// **The contact opens first** (issue #442), before File 0 is read, and the
/// volume is attached to it once the catalog has resolved it by uuid. The
/// drive is open from the first step, so a refusal at any later one — a tape
/// the catalog does not know, a destination that is not empty — is a contact
/// closed `failed` with its reason ([`refuse_loaded_contact`]), as a named
/// volume's wrong tape is; and the restore that follows is the SAME contact
/// ([`restore_unit_in_contact`]), not a second one. A refusal writes no
/// `restores` row: the restore never began, as a named volume's refusals
/// before the drive write none.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_unit_from_loaded_store(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    unit_name: &str,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    version: Option<i64>,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<RestoreReport> {
    let req = RestoreRequest {
        unit: unit_name,
        target,
        from: None,
        version,
        options: options.clone(),
        dry_run: false,
    };
    restore_unit_from_loaded_bay(conn, paths, config, &req, &mut FixedBay(store), site)
}

/// [`restore_unit_from_loaded_store`] over a [`Bay`]: the drive that can
/// also be asked for another cartridge. `req` is a request with no volume
/// named (`from` is `None`): the tape names itself; it is not a dry run.
pub(crate) fn restore_unit_from_loaded_bay(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RestoreRequest<'_>,
    bay: &mut dyn Bay,
    site: ContactSite<'_>,
) -> Result<RestoreReport> {
    let (unit_name, target, options, version) = (req.unit, req.target, &req.options, req.version);
    let started_at = restore_record::now_sqlite();
    let open = site.open_contact(conn, None);
    let kind = target.kind();
    let (found, primed) = match crate::volume::loaded::identify(conn, bay.store()) {
        Ok((found, peeked)) => (found, peeked.into_file0()),
        Err(e) => return refuse_loaded_contact(conn, open, &site, kind, e),
    };
    open.record_volume(found.volume_id);
    crate::volume::loaded::announce("restoring from", &found);
    let (selection, _plan) =
        match plan_before_tape(conn, unit_name, &found.label, target, options, version) {
            Ok(planned) => planned,
            Err(e) => return refuse_loaded_contact(conn, open, &site, kind, e),
        };
    restore_unit_in_contact(
        conn,
        paths,
        config,
        open,
        Some(found.volume_id),
        &started_at,
        unit_name,
        &found.label,
        selection.version,
        target,
        options,
        bay,
        primed,
        &site,
    )
}

/// Close the contact of a no-label restore (issue #435) that was refused
/// after its drive was opened and File 0 read (issue #442): `failed`, with
/// the reason, and the one post-command reading every contact takes. The
/// refusal goes out unchanged.
///
/// The reading and the timings name the volume the catalog resolved
/// ([`OpenContact::record_volume`]), none when it resolved none (a tape it
/// does not know). `kind` names the restore for its phase timings, which
/// have no volume to be recorded against in that case and are drained.
fn refuse_loaded_contact<T>(
    conn: &Connection,
    open: OpenContact<'_>,
    site: &ContactSite<'_>,
    kind: &str,
    e: TapectlError,
) -> Result<T> {
    let mut r = Err(e);
    open.end(
        conn,
        site,
        &mut r,
        &mut Plain,
        Timings::VolumeOrDrain(&format!("restore {kind}")),
    );
    r
}

/// The restore's checks that need no tape and no file table (issue #406), in
/// the order an operator would want them named: a leftover scratch
/// directory, the destination. (The requested file is checked against the
/// file table by [`plan_restore`], and the space after it.)
/// The refusal of a scratch directory that is already there: at the
/// preflight, and again where it is made, inside the contact (review 15 #45,
/// X1-1: an entry made in between, a symlink included, is never used).
fn scratch_exists(scratch: &Path) -> TapectlError {
    TapectlError::Other(format!(
        "refusing to restore: the scratch directory {} already exists. A restore that was \
         killed (or lost power) leaves it behind, and it may hold the restored file. \
         Remove it (`rm -rf {}`) and run the restore again. Nothing was read from tape.",
        scratch.display(),
        scratch.display()
    ))
}

/// Make `restore file`'s scratch directory, which holds decrypted plaintext:
/// mode 0700, and only a new one (review 15 #45, X1-1). Its parent is made
/// as needed; the directory itself is never taken over, so a symlink or a
/// directory planted at the name since the preflight is refused, not
/// extracted through.
fn make_scratch(scratch: &Path) -> Result<RestoreScratch> {
    use std::os::unix::fs::DirBuilderExt;
    let cannot = |e: std::io::Error| {
        TapectlError::Other(format!(
            "cannot create the restore scratch directory {}: {e}",
            scratch.display()
        ))
    };
    if let Some(parent) = scratch.parent() {
        fs::create_dir_all(parent).map_err(cannot)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(scratch) {
        Ok(()) => Ok(RestoreScratch(scratch.to_path_buf())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(scratch_exists(scratch)),
        Err(e) => Err(cannot(e)),
    }
}

fn preflight_checks(
    target: RestoreTarget<'_>,
    scratch: &Path,
    options: &RestoreOptions,
) -> Result<()> {
    let destination = Path::new(target.destination());

    // `restore file` extracts into a scratch directory first. One that
    // already exists is a killed restore's: its guard never ran, and it may
    // hold a restored file. Never mixed with a new one, never silently
    // removed. (A restore of a unit makes none.)
    if matches!(target, RestoreTarget::File { .. }) && fs::symlink_metadata(scratch).is_ok() {
        return Err(scratch_exists(scratch));
    }

    // The destination. `restore unit` wants an empty (or new) directory: tar
    // keeps an existing file rather than overwrite it, which would be found
    // only after the whole unit was read and extracted. `restore file`
    // places one file, so only that one name matters.
    if !options.overwrite {
        match target {
            RestoreTarget::Unit { .. } => {
                if let Some(entry) = first_entry(destination)? {
                    return Err(TapectlError::Other(format!(
                        "refusing to restore into {}: it is not empty (it holds \"{entry}\", \
                         and maybe more). tar would keep every existing file that collides with \
                         one from the tape, so the result would not be what is on tape. Restore \
                         into an empty or new directory, or pass --overwrite to replace what \
                         collides. Nothing was read from tape.",
                        destination.display()
                    )));
                }
            }
            RestoreTarget::File { file_path, .. } => {
                let placed = placed_path(destination, file_path);
                if fs::symlink_metadata(&placed).is_ok() {
                    return Err(TapectlError::Other(format!(
                        "refusing to restore \"{file_path}\": {} already exists. Choose another \
                         --to, move that file away, or pass --overwrite to replace it. Nothing \
                         was read from tape.",
                        crate::volume::index::escape_os(placed.as_os_str())
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The first entry of `dir`, or `None` when it is empty or does not exist
/// yet. A path that exists and is not a directory is refused.
fn first_entry(dir: &Path) -> Result<Option<String>> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries
            .next()
            .transpose()?
            .map(|e| crate::volume::index::escape_os(&e.file_name()).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Err(TapectlError::Other(
            format!("--to {} exists and is not a directory", dir.display()),
        )),
        Err(e) => Err(TapectlError::Other(format!(
            "cannot read the destination {}: {e}",
            dir.display()
        ))),
    }
}

/// Where `restore file` puts `file_path` (in the escaped form, §1.5): its
/// last component, as the bytes it is, directly in the destination (the
/// directory the operator named).
fn placed_path(destination: &Path, file_path: &str) -> PathBuf {
    let name = crate::volume::index::on_disk(file_path);
    destination.join(name.file_name().unwrap_or(name.as_os_str()))
}

/// Refuse a restore the disk cannot hold, before the first slice is read
/// (issue #406), for what THIS restore writes ([`RestorePlan`]):
///
/// - **`restore unit`**: the members' own length in the destination, about
///   the unit's size. Nothing of a slice is ever on disk: each is held in
///   memory while its members are cut out and handed to tar.
/// - **`restore file`**: the one file (and the target of a hard link) is
///   extracted in scratch and then moved into place, which costs nothing
///   more on one filesystem.
///
/// RESTORE.sh's `check_space` (the heir's path) asks for its own figure.
fn check_restore_space(destination: &Path, scratch: &Path, plan: &RestorePlan) -> Result<()> {
    let why = if plan.file_size.is_some() {
        "A restore file extracts the file in the scratch directory and then moves it into place, \
         so it needs the file's size."
    } else {
        "A restore feeds each member to tar as its slice is read, and so needs about the unit's \
         size in --to; no slice is written to disk."
    };
    match space_needs(destination, scratch, plan.bytes, plan.file_size) {
        Some(needs) => require_space(&needs, why, plan.file_size.is_some()),
        None => Ok(()),
    }
}

/// Disk a restore takes on one filesystem: `kept` stays (the restored
/// files), `transient` is gone when the restore ends (its scratch).
#[derive(Debug, Clone)]
struct SpaceNeed {
    /// An existing directory on the filesystem — where free space is asked.
    dir: PathBuf,
    /// Its `st_dev`; `None` when it cannot be read (then counted with every
    /// other unknown: over-ask, never under-ask).
    dev: Option<u64>,
    kept: i64,
    transient: i64,
}

/// What one restore needs, per filesystem ([`check_restore_space`] says what
/// and why): `bytes` is what is extracted, `file_size` the one file a
/// `restore file` places. `None` when the filesystems cannot be found: then
/// the check is skipped, with a warning.
fn space_needs(
    destination: &Path,
    scratch: &Path,
    bytes: i64,
    file_size: Option<i64>,
) -> Option<Vec<SpaceNeed>> {
    let scratch_root = scratch.parent().unwrap_or(scratch);
    let (Some(scratch_fs), Some(dest_fs)) = (existing(scratch_root), existing(destination)) else {
        warn!(
            destination = %destination.display(),
            scratch = %scratch_root.display(),
            "cannot find the filesystem a restore would write to; continuing without the space \
             check"
        );
        return None;
    };
    let dev = |dir: &Path| {
        fs::metadata(dir)
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::dev(&m))
    };
    let (scratch_dev, dest_dev) = (dev(&scratch_fs), dev(&dest_fs));
    // One filesystem unless proven otherwise: over-ask, never under-ask.
    let same_fs = scratch_dev.is_none() || dest_dev.is_none() || scratch_dev == dest_dev;
    let need = |dir: &PathBuf, dev: Option<u64>, kept: i64, transient: i64| SpaceNeed {
        dir: dir.clone(),
        dev,
        kept,
        transient,
    };
    Some(match (file_size, same_fs) {
        // `restore file` extracts into scratch, then renames into place,
        // which costs nothing more on one filesystem.
        (Some(file), true) => vec![need(&dest_fs, dest_dev, 0, bytes.max(file))],
        // ...and is a copy across two.
        (Some(file), false) => vec![
            need(&scratch_fs, scratch_dev, 0, bytes.max(file)),
            need(&dest_fs, dest_dev, file, 0),
        ],
        (None, _) => vec![need(&dest_fs, dest_dev, bytes, 0)],
    })
}

/// Refuse when a filesystem cannot hold `needs`: per filesystem, everything
/// kept plus the largest transient — restores of a set run one after
/// another, each removing its scratch before the next (issue #398).
///
/// `scratch_helps` is whether `--scratch DIR` changes what the restore needs:
/// only `restore file` extracts in the scratch directory; a restore of a
/// unit writes no slice to disk, so its refusal must not send the operator to
/// a flag that cannot get past it (#594).
fn require_space(needs: &[SpaceNeed], why: &str, scratch_helps: bool) -> Result<()> {
    let mut by_fs: Vec<(Option<u64>, PathBuf, i64, i64)> = Vec::new();
    for n in needs {
        match by_fs.iter_mut().find(|(dev, ..)| *dev == n.dev) {
            Some((_, _, kept, transient)) => {
                *kept += n.kept;
                *transient = (*transient).max(n.transient);
            }
            None => by_fs.push((n.dev, n.dir.clone(), n.kept, n.transient)),
        }
    }
    for (_, dir, kept, transient) in by_fs {
        let bytes = kept + transient;
        let Some(free) = restore_free_bytes(&dir) else {
            warn!(
                path = %dir.display(),
                "cannot measure free disk space; continuing without the check"
            );
            continue;
        };
        info!(
            path = %dir.display(),
            needs = %crate::util::format_bytes_binary(bytes),
            free = %crate::util::format_bytes_binary(free),
            "restore disk space"
        );
        if free < bytes {
            return Err(TapectlError::Other(format!(
                "not enough disk space in {} for this restore: it needs about {}, and {} is \
                 free. Nothing was read from tape. {why} Free space there, choose a larger disk \
                 with --to{}. (--no-space-check skips this check, for a filesystem that holds \
                 more than it reports free, such as a compressed or thin-provisioned one.)",
                dir.display(),
                crate::util::format_bytes_binary(bytes),
                crate::util::format_bytes_binary(free),
                if scratch_helps {
                    ", or put the file's extraction on another disk with --scratch DIR"
                } else {
                    ""
                },
            )));
        }
    }
    Ok(())
}

/// `path` itself if it exists, else its nearest existing ancestor — where
/// a directory the restore will create gets its space from. A relative path
/// is taken from the working directory, as every later step takes it, so a
/// bare `--to restored` that does not exist yet is measured on the working
/// directory's filesystem rather than not at all.
fn existing(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_relative() {
        std::env::current_dir().ok()?.join(path)
    } else {
        path.to_path_buf()
    };
    absolute
        .ancestors()
        .find(|p| p.exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
thread_local! {
    /// Test-only: the free space [`restore_free_bytes`] reports on this
    /// thread, so the space refusal can be driven without filling a disk.
    static RESTORE_FREE_OVERRIDE: std::cell::Cell<Option<i64>> =
        const { std::cell::Cell::new(None) };
}

/// Test-only: pretend every filesystem a restore checks has `bytes` free, on
/// this test's thread, until dropped.
#[cfg(test)]
pub(crate) struct RestoreFreeOverride;
#[cfg(test)]
impl RestoreFreeOverride {
    pub(crate) fn set(bytes: i64) -> Self {
        RESTORE_FREE_OVERRIDE.with(|c| c.set(Some(bytes)));
        Self
    }
}
#[cfg(test)]
impl Drop for RestoreFreeOverride {
    fn drop(&mut self) {
        RESTORE_FREE_OVERRIDE.with(|c| c.set(None));
    }
}

/// Bytes an unprivileged process can still write under `dir` (`f_bavail` x
/// `f_frsize`, the same arithmetic as `stage create`'s space check), or
/// `None` when `statvfs` cannot say.
fn restore_free_bytes(dir: &Path) -> Option<i64> {
    #[cfg(test)]
    if let Some(free) = RESTORE_FREE_OVERRIDE.with(|c| c.get()) {
        return Some(free);
    }
    let stat = nix::sys::statvfs::statvfs(dir).ok()?;
    let free = (stat.blocks_available() as u64).saturating_mul(stat.fragment_size());
    Some(i64::try_from(free).unwrap_or(i64::MAX))
}

/// `restore raw-volume` over an already-open store — the heir/DR dump
/// (ADR-0005), with its contact recorded.
///
/// A thin wrapper around [`crate::volume::raw::restore_raw_selected`], which stays
/// `Connection`-free on purpose: it is the function an heir runs with no
/// catalog at all, and giving it a database would be giving it the thing the
/// whole path exists to do without. The contact is bookkeeping ABOUT that
/// dump, not part of it, so it belongs here.
///
/// **`site`'s medium is what the CLI read off the cartridge's MAM** (issue
/// #316) — the same one-parameter shape as [`restore_unit_from_store`].
/// This used to be hard-coded `Medium::NotAttempted`, so every raw-volume
/// contact said "no MAM read is attempted on this path" (both since removed
/// as vocabulary with no writer, issue #318) while the CLI arm had in fact read the MAM in `check_read_contact`
/// (issue #166) and the journal recorded that read (issue #297) — the
/// contact denied a read its own journal rows proved. The CLI now takes the
/// same two reads every other read path takes (ADR-0013 §5):
/// `check_read_contact`, then [`crate::volume::binding::loaded_medium`],
/// whose [`MamInfo`](crate::tape::mam::MamInfo) is what the site's
/// `Medium` carries.
///
/// Taking the second read rather than justifying one: the first read hands
/// back only a verdict and a raw capture, not the parsed `MamInfo` a contact
/// records, so without the second there is no serial or load count to put
/// on the row. It does not compromise ADR-0005: the chip is part of the
/// CARTRIDGE, not the catalog, and nothing here corroborates or refuses on
/// it — `ContactGuard::open` only records. A DR machine with no backend gets
/// `Medium::NoBackend` (no read happened, `REASON_NO_BACKEND_CONFIGURED`);
/// one whose catalog never saw this cartridge gets
/// `REASON_SERIAL_UNREGISTERED`, which is the honest answer. `volume_id` is
/// NULL: this path runs against whatever tape is loaded and names none.
///
/// The site carries both MAM captures the CLI took before the store opened
/// (`ContactSite::with_mam_reads`, issue #297), journalled against this
/// contact when it opens.
///
/// `selection` names the files dumped (`--positions`, `--only`; issue #417):
/// [`RawSelection::all`](crate::volume::raw::RawSelection::all) is every one.
pub fn restore_raw_volume(
    conn: &Connection,
    store: &mut dyn Store,
    dest: &Path,
    expect_label: Option<&str>,
    selection: &crate::volume::raw::RawSelection,
    site: ContactSite<'_>,
) -> Result<crate::volume::raw::RawRestoreReport> {
    let started_at = restore_record::now_sqlite();
    // The post-command health reading (issue #320), on every outcome — a
    // dump that failed its checksums is exactly when the read-error
    // counters matter. The heir's dump itself stays `Connection`-free.
    // Issue #386: the phases are in the session log; a raw dump names no
    // catalog volume to record them against, so they go no further.
    site.run(
        conn,
        None,
        Timings::Drain,
        |_| {
            let phase = progress::phase("dump", None);
            let r = crate::volume::raw::restore_raw_selected(store, dest, expect_label, selection);
            if r.is_ok() {
                phase.done();
            } else {
                drop(phase);
            }
            r
        },
        &mut RawFollow {
            conn,
            started_at,
            dest,
            expect_label,
        },
    )
}

/// A raw dump's part of its contact besides the dump
/// ([`restore_raw_volume`]).
struct RawFollow<'r> {
    conn: &'r Connection,
    started_at: String,
    dest: &'r Path,
    expect_label: Option<&'r str>,
}

impl Follow<crate::volume::raw::RawRestoreReport> for RawFollow<'_> {
    fn ending(&self, r: &Result<crate::volume::raw::RawRestoreReport>) -> Ending {
        // A dump whose checksums did not all verify, or that could not read a
        // file it was asked for, is how this contact ENDED, even though the
        // function returns `Ok`: the CLI's exit status says the same thing
        // (`RawRestoreReport::failure`, item 349 Q32).
        match r.as_ref().map(|report| report.failure()) {
            Ok(Some(why)) => Ending {
                outcome: contact::OUTCOME_FAILED,
                detail: Some(why),
            },
            _ => Ending::of(r),
        }
    }

    /// The `restores` row is written between the close and the sweep, as it
    /// always was: its outcome is the contact's own.
    fn after_close(
        &mut self,
        contact_id: Option<i64>,
        r: &mut Result<crate::volume::raw::RawRestoreReport>,
    ) {
        let ending = self.ending(r);
        // The restore's own record (issue #306), the same outcome as its
        // contact. `volume_label` is what the TAPE said, or what was asked for
        // when the dump failed before File 0 could say; `volume_id` is NULL,
        // as on the contact: this path names no catalog row (ADR-0005).
        let report = r.as_ref().ok();
        restore_record::record(
            self.conn,
            &RestoreRecord {
                contact_id,
                volume_id: None,
                volume_label: report.map(|rep| rep.label.as_str()).or(self.expect_label),
                unit_id: None,
                unit_name: None,
                version: None,
                kind: restore_record::KIND_RAW_VOLUME,
                file_path: None,
                destination: &self.dest.to_string_lossy(),
                started_at: &self.started_at,
                outcome: ending.outcome,
                error: ending.detail.as_deref(),
                slices_read: None,
                bytes_restored: report.map(|rep| rep.bytes_written as i64),
                files_restored: report.map(|rep| rep.files_dumped as i64),
                tar: None,
                tar_version: None,
            },
        );
    }
}

/// [`restore`] of a named volume minus the tape device — everything from
/// the contact corroboration through the tar extract.
///
/// Split at the store seam for the reason ADR-0006 gives generally and
/// [`crate::volume::verify::volume_verify_with_store`] already demonstrates:
/// with a `&mut dyn Store` the contact discipline is exercisable against a
/// `MemStore` with no hardware, which is the only way to prove that restore
/// actually corroborates (issue #193: "a contact that skips corroboration is
/// the defect returning"). [`restore`] keeps the drive-only parts.
///
/// Re-runs the unit/tenant/position lookups rather than taking them as
/// arguments: they are three indexed reads against an open connection, and a
/// function that cannot be called on its own is not a seam.
///
/// **Writes the `restores` row** (issue #306) once the contact has closed,
/// on every outcome — this seam is where the contact opens, so it is where
/// "after the contact opened" begins. Nothing before `site.open` records a
/// restore: a refusal upstream of the drive is not one.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_unit_from_store(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    unit_name: &str,
    volume_label: &str,
    version: i64,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<RestoreReport> {
    restore_unit_from_bay(
        conn,
        paths,
        config,
        unit_name,
        volume_label,
        version,
        target,
        options,
        &mut FixedBay(store),
        site,
    )
}

/// [`restore_unit_from_store`] over a [`Bay`] — the drive that can also be
/// asked for another cartridge when a slice is damaged (issue #480).
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_unit_from_bay(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    unit_name: &str,
    volume_label: &str,
    version: i64,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    bay: &mut dyn Bay,
    site: ContactSite<'_>,
) -> Result<RestoreReport> {
    // The volume the restore names, looked up here only so the contact can
    // reference it. An absent row is not an absent contact: the tape in the
    // drive was still read (File 0, below), which is exactly the situation a
    // `volume_id` this command cannot resolve describes.
    let volume_id: Option<i64> = queries::volume_id(conn, volume_label)?;
    let started_at = restore_record::now_sqlite();
    let open = site.open_contact(conn, volume_id);
    restore_unit_in_contact(
        conn,
        paths,
        config,
        open,
        volume_id,
        &started_at,
        unit_name,
        volume_label,
        version,
        target,
        options,
        bay,
        None,
        &site,
    )
}

/// [`restore_unit_from_store`] from the moment its contact is open: the
/// restore itself, the `restores` row, the one post-command reading and the
/// phase timings. Split out for issue #442 — the loaded-tape restore opens
/// the same contact before it can know the volume, and ends in this.
///
/// `primed` is File 0's head, when the loaded-tape path has already read it
/// to identify the volume: lent to the first contact check so the tape is
/// asked for File 0 once.
#[allow(clippy::too_many_arguments)]
fn restore_unit_in_contact(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    open: OpenContact<'_>,
    volume_id: Option<i64>,
    started_at: &str,
    unit_name: &str,
    volume_label: &str,
    version: i64,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    bay: &mut dyn Bay,
    primed: Option<Vec<u8>>,
    site: &ContactSite<'_>,
) -> Result<RestoreReport> {
    let contact_id = open.id();
    let mut trace = RestoreTrace::default();
    let mut supply = Supply::start(conn, bay, open, volume_id, volume_label, *site);
    supply.prime(primed);
    supply.set_subject(format!("unit \"{unit_name}\" v{version}"));
    let r = restore_unit_contacted(
        conn,
        paths,
        config,
        unit_name,
        volume_label,
        version,
        target,
        options,
        &mut supply,
        &mut trace,
    );
    // The last cartridge's contact closes with the outcome and takes its one
    // post-command health reading (issue #320): a restore that failed on a
    // read error is precisely the contact whose counters matter. A swap
    // closed the earlier cartridges' contacts the same way, each with its own
    // reading, so no contact has two and none has none.
    supply.finish(r.as_ref().err());
    record_restore(
        conn,
        RecordAt {
            contact_id,
            volume_id,
            volume_label,
            started_at,
        },
        unit_name,
        version,
        target,
        r.as_ref().err(),
        &trace,
    );
    // Issue #386: this restore's phases, on every outcome.
    if let Some(id) = volume_id {
        crate::db::phase_timings::record_drained(
            conn,
            &format!("restore {}", target.kind()),
            crate::db::phase_timings::Subject::Volume(id),
        );
    }
    r
}

/// [`restore_unit_from_store`] minus the contact bookkeeping. Fills
/// `trace` as it goes, so the seam can record what was measured whether or
/// not this returns `Ok`.
#[allow(clippy::too_many_arguments)]
fn restore_unit_contacted(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    unit_name: &str,
    volume_label: &str,
    version: i64,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    supply: &mut Supply<'_, '_, '_>,
    trace: &mut RestoreTrace,
) -> Result<RestoreReport> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;
    let tenant = queries::get_tenant_by_id(conn, unit.tenant_id)?
        .ok_or_else(|| TapectlError::Other("tenant not found".into()))?;
    // ONE version's slices (issue #315). The version is resolved by the
    // caller — `restore` before it opens the drive — and passed here
    // concretely, so the version counted and the version read are the same.
    let selection = select_write_positions(conn, unit_name, volume_label, Some(version))?;

    supply.corroborate_first(volume_label)?;

    // ONE plan, decided again exactly as `restore_through_drive`'s preflight
    // decided it before the drive opened: which members, and so which
    // slices, this restore reads.
    let scratch = scratch_dir(Path::new(target.destination()), options.scratch.as_deref());
    let plan = plan_restore(conn, &selection, target)?;

    // #478, item 266: a version read across cartridges needs a person to
    // change them. With nobody at the terminal the other cartridges are not
    // offered: the restore takes the files this tape holds whole and lists
    // the rest, which is on the other cartridges (R6, R7). It is said first.
    if !supply.attended() {
        let legs = span::legs(&plan.positions);
        if legs
            .iter()
            .any(|r| Some(r.volume_id) != supply.here_volume())
        {
            warn!(
                "{}",
                span::unattended_note(
                    conn,
                    &format!("unit \"{unit_name}\" version {version}"),
                    &legs,
                )
            );
        }
    }

    let loaded = load_identities(conn, paths, &tenant, &options.keys)?;
    let substitutions_before = supply.substitutions.len();
    restore_planned(
        conn,
        config,
        unit_name,
        version,
        &plan,
        target,
        options,
        &scratch,
        &loaded.identities,
        supply,
        trace,
    )
    .map_err(|e| name_keys_given(e, &options.keys, &loaded))
    .map_err(|e| {
        if trace.tar.is_some() {
            with_id_map(e, &id_map_of(conn, plan.stage_set_id))
        } else {
            e
        }
    })?;

    info!(unit = unit_name, volume = volume_label, "restore complete");

    Ok(RestoreReport {
        unit_name: unit_name.to_string(),
        volume_label: volume_label.to_string(),
        version,
        slices: plan.positions.len(),
        destination: target.destination().to_string(),
        dry_run: false,
        success: true,
        substitutions: supply.substitutions[substitutions_before..].to_vec(),
        filled: trace.filled.clone(),
        id_map: id_map_of(conn, plan.stage_set_id),
        tar_said: trace.tar_said.clone(),
        left_out_slices: Vec::new(),
        left_out: None,
    })
}

/// Corroborate at contact (ADR-0012, issue #193), before a scratch
/// directory is made, before a key is loaded and before a single slice is
/// read. Restoring from the wrong tape used to surface as a per-slice
/// sha256 failure with no word about why. Reads File 0.
///
/// The same File 0 is also checked for whether this tapectl can read the
/// tape at all (ADR-0012 2026-10-06 item 15, #476): a `requires` naming a
/// feature it does not know, another magic or layout, or claims that do not
/// parse refuse with the text `volume::raw` and `volume::rebuild` give, ahead
/// of the identity check. It rides the one File 0 read the contact already
/// takes ([`crate::volume::binding::File0Facts::unreadable`]), so it costs the tape nothing; a File 0
/// that could not be read at all is an absence and proceeds, as before. This
/// is where every restore of slices (`restore unit`, `restore file`,
/// `restore volume`, with or without a label, streamed or `--spool`ed)
/// meets the tape; `restore raw` has its own check in `volume::raw`.
fn corroborate_at_contact(
    conn: &Connection,
    volume_label: &str,
    store: &mut dyn Store,
    medium_serial: Option<&str>,
) -> Result<()> {
    let volume_id: i64 = queries::volume_id(conn, volume_label)?
        .ok_or_else(|| TapectlError::VolumeNotFound(volume_label.to_string()))?;
    let phase = progress::phase("identify", None);
    let file0 = crate::volume::binding::read_file0_facts(store).readable()?;
    let medium = crate::volume::binding::MediumFacts::new(medium_serial.map(str::to_string), file0);
    crate::volume::binding::corroborate_volume(conn, volume_id, volume_label, &medium)?;
    phase.done();
    Ok(())
}

/// The contact a `restores` row hangs under (issue #306).
#[derive(Clone, Copy)]
struct RecordAt<'a> {
    contact_id: Option<i64>,
    volume_id: Option<i64>,
    volume_label: &'a str,
    started_at: &'a str,
}

/// The restore's own record: what came back, where to, how it ended, and
/// tar's report verbatim. Best-effort, like the contact row — the result is
/// decided and this cannot change it.
fn record_restore(
    conn: &Connection,
    at: RecordAt<'_>,
    unit_name: &str,
    version: i64,
    target: RestoreTarget<'_>,
    error: Option<&TapectlError>,
    trace: &RestoreTrace,
) {
    let (outcome, error) = match error {
        None => (contact::OUTCOME_OK, None),
        Some(e) => (contact::OUTCOME_FAILED, Some(e.to_string())),
    };
    let files_restored = match target {
        RestoreTarget::Unit { .. } => trace.files_restored,
        RestoreTarget::File { .. } => trace.placed.then_some(1),
    };
    let unit_id = queries::get_unit_by_name(conn, unit_name)
        .ok()
        .flatten()
        .map(|u| u.id);
    restore_record::record(
        conn,
        &RestoreRecord {
            contact_id: at.contact_id,
            volume_id: at.volume_id,
            volume_label: Some(at.volume_label),
            unit_id,
            unit_name: Some(unit_name),
            version: Some(version),
            kind: target.kind(),
            file_path: target.file_path(),
            destination: target.destination(),
            started_at: at.started_at,
            outcome,
            error: error.as_deref(),
            slices_read: Some(trace.slices_read),
            bytes_restored: Some(trace.bytes_decrypted),
            files_restored,
            tar: trace.tar.as_ref(),
            tar_version: trace.tar_version.as_deref(),
        },
    );
}

/// Every secret key the tenant owns, and the operator's, for trial
/// decryption — plus the identities given with `--key` (item 107), which
/// add to the home's and replace nothing. Ownership comes from the
/// catalog's key rows, so tenant `family` no longer also loads tenant
/// `family-old`'s keys; with no row (after `catalog rebuild`) a file goes to
/// every tenant it may belong to, so a tenant's own key is never withheld
/// (issue #350, keys::KeyOwners).
fn load_identities(
    conn: &Connection,
    paths: &TapectlPaths,
    tenant: &crate::db::models::Tenant,
    given: &[keys::KeyFile],
) -> Result<keys::LoadedIdentities> {
    // A key file that cannot be read or parsed is skipped while another
    // identity loads, and named in the refusal when none does (T7), or when
    // the slice then opens with none of those that did (Q57,
    // [`name_keys_given`]).
    let mut loaded = keys::load_tenant_identities(conn, &paths.keys_dir, &tenant.name)?;
    if !tenant.is_operator {
        if let Some(operator) = queries::get_operator_tenant(conn)? {
            let op = keys::load_tenant_identities(conn, &paths.keys_dir, &operator.name)?;
            loaded.identities.extend(op.identities);
            loaded.skipped.extend(op.skipped);
        }
    }
    loaded
        .identities
        .extend(keys::KeyFile::all_identities(given));
    if loaded.identities.is_empty() {
        return Err(TapectlError::Encryption(if loaded.skipped.is_empty() {
            format!("no secret keys found for tenant \"{}\"", tenant.name)
        } else {
            format!(
                "no secret keys found for tenant \"{}\": every key file it may use could \
                 not be read or parsed: {}",
                tenant.name,
                loaded.skipped_list()
            )
        }));
    }
    Ok(loaded)
}

/// The refusal a restore gives when no identity it holds opens a slice —
/// the decrypt failure `chunks::open` reports for age's `NoMatchingKeys`,
/// whose own wording is the needle so a change of it cannot desynchronise.
pub(crate) fn is_no_matching_key(e: &TapectlError) -> bool {
    e.to_string()
        .contains(&age::DecryptError::NoMatchingKeys.to_string())
}

/// A restore that found no identity to open a slice, told which `--key`
/// files were given (item 107): the same refusal as without `--key`, with
/// the files the operator tried named after it. Any other error, and any
/// restore with no `--key`, passes through untouched.
///
/// The same refusal also names the key files of the tenant (or the operator)
/// that could not be read or parsed and were skipped (`skipped`, from
/// [`load_identities`]; Q57, ADR-0012 item 352): one of them may be the key
/// that opens this slice.
fn name_keys_given(
    e: TapectlError,
    given: &[keys::KeyFile],
    skipped: &keys::LoadedIdentities,
) -> TapectlError {
    if !is_no_matching_key(&e) || (given.is_empty() && skipped.skipped.is_empty()) {
        return e;
    }
    let mut out = e.to_string();
    if !given.is_empty() {
        out.push_str(&format!(
            " (none of the identities in the --key file(s) given — {} — nor the home's own \
             keys opens this slice)",
            keys::KeyFile::describe(given),
        ));
    }
    if !skipped.skipped.is_empty() {
        out.push_str(&format!(
            " (these key files could not be read or parsed, and were skipped: {})",
            skipped.skipped_list()
        ));
    }
    TapectlError::Encryption(out)
}

/// Which slices one restore reads, and what it writes — decided from the
/// catalog before the drive is opened ([`plan_restore`]).
#[derive(Debug, Clone)]
pub(crate) struct RestorePlan {
    pub(crate) stage_set_id: i64,
    /// The slices to read, in slice order, each with the volume it is read
    /// from: those that hold the members asked for (`restore unit`: every
    /// member, so every slice that holds one; `restore file`: only the
    /// slices of the file, and of a hard link's target).
    pub(crate) positions: Vec<WritePositionInfo>,
    /// What the restore extracts: the members' length in the stream.
    pub(crate) bytes: i64,
    /// `restore file`: the size of the file asked for.
    pub(crate) file_size: Option<i64>,
    /// The slices of the version no live volume holds, by number, each with
    /// its reason ([`RestoreSelection::unheld`]).
    pub(crate) unheld: std::collections::BTreeMap<i64, String>,
}

/// What the catalog records of one staging that a read needs: its slice
/// size, how its slices are packed, and where each slice begins in the
/// stream.
pub(crate) struct StageFacts {
    pub(crate) slice_size: u64,
    pub(crate) compression: Option<Algorithm>,
    pub(crate) offsets: std::collections::BTreeMap<i64, u64>,
}

/// The facts of stage set `stage_set_id`, checked against its file table:
/// each slice's offset is the sum of the sizes of the slices before it
/// (invariant 13: the slices joined are the stream), and the table says the
/// same wherever it says anything. A catalog and a table that disagree are
/// refused here, by name, before any tape is touched.
pub(crate) fn stage_facts(
    conn: &Connection,
    stage_set_id: i64,
    rows: &[filetable::Row],
) -> Result<StageFacts> {
    let (slice_size, compression): (i64, Option<String>) = conn.query_row(
        "SELECT slice_size, compression FROM stage_sets WHERE id = ?1",
        params![stage_set_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let slice_size = u64::try_from(slice_size)
        .ok()
        .filter(|s| *s > 0)
        .ok_or_else(|| {
            TapectlError::Other(format!(
                "stage set {stage_set_id} records a slice size of {slice_size}: no read can be \
                 planned from it. Nothing was read from tape."
            ))
        })?;
    let compression = match compression.as_deref() {
        None => None,
        Some(name) => crate::staging::pack::packing(name, None)?.map(|p| p.algorithm),
    };
    let mut stmt = conn.prepare(
        "SELECT slice_number, size_bytes FROM stage_slices
          WHERE stage_set_id = ?1 ORDER BY slice_number",
    )?;
    let sizes = stmt
        .query_map(params![stage_set_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut offsets = std::collections::BTreeMap::new();
    let mut at = 0u64;
    for (n, size) in sizes {
        offsets.insert(n, at);
        at += u64::try_from(size).unwrap_or(0);
    }
    for (&n, &at) in &offsets {
        if let Some(start) = filetable::slice_start(rows, slice_size, n as u64) {
            if start != at {
                return Err(TapectlError::Other(format!(
                    "the catalog and the file table of stage set {stage_set_id} disagree about \
                     slice {n}: the slices before it hold {at} bytes of the stream, and the \
                     table begins its first member at {start}. Nothing was read from tape; \
                     `tapectl audit` names the rows."
                )));
            }
        }
    }
    Ok(StageFacts {
        slice_size,
        compression,
        offsets,
    })
}

/// The members a restore of `target` feeds, in stream order: the whole
/// unit, or the one file (and a hard link's target before it). A path the
/// version did not archive, or a folder, is refused by name.
pub(crate) fn members_of_target<'r>(
    rows: &'r [filetable::Row],
    unit_name: &str,
    version: i64,
    target: RestoreTarget<'_>,
) -> Result<Vec<&'r filetable::Row>> {
    match target {
        RestoreTarget::Unit { .. } => Ok(filetable::select(rows, &["."])),
        RestoreTarget::File { file_path, .. } => {
            let members = filetable::select(rows, &[file_path]);
            let asked = file_path.strip_prefix("./").unwrap_or(file_path);
            let asked = asked.trim_end_matches('/');
            match rows.iter().find(|r| r.path == asked) {
                None => Err(TapectlError::Other(format!(
                    "unit \"{unit_name}\" version {version} has no file \"{file_path}\" in its \
                     file table, so the tape was not touched. A path is relative to the unit's \
                     root and matched exactly, by the name's own bytes: `catalog list` and \
                     `catalog search` show a name escaped (`\\\\` for a backslash, `\\xHH` for a \
                     byte that is not UTF-8), and a name so shown is typed as the bytes it \
                     stands for, for example `$'caf\\xe9.txt'` in bash. \
                     `tapectl catalog search \"<words of the name>\" \
                     --all-versions` finds one and names the versions that hold it (without \
                     `--all-versions` it searches each unit's newest version only), and \
                     `tapectl catalog list {unit_name}` lists the newest version's files."
                ))),
                Some(row) if row.kind == Kind::Folder => Err(TapectlError::Other(format!(
                    "\"{file_path}\" is a directory in unit \"{unit_name}\" version {version}; \
                     `restore file` restores one file. Restore the unit (`tapectl restore unit`) \
                     and take the directory from it. Nothing was read from tape."
                ))),
                Some(_) => Ok(members),
            }
        }
    }
}

/// Decide what a restore of `selection` reads (issue #411), with no tape:
/// the staging's file table gives the members, and the members give the
/// slices ([`filetable::slices_of`]). `restore file` reads only the slices of
/// its file; `restore unit` those that hold a member. A staging with no file
/// table cannot be read by tapectl: `catalog rebuild --from-volume` brings
/// the table back from a tape that carries it.
pub(crate) fn plan_restore(
    conn: &Connection,
    selection: &RestoreSelection,
    target: RestoreTarget<'_>,
) -> Result<RestorePlan> {
    let unit_name: String = conn.query_row(
        "SELECT u.name FROM stage_sets ss
           JOIN snapshots s ON s.id = ss.snapshot_id
           JOIN units u ON u.id = s.unit_id
          WHERE ss.id = ?1",
        params![selection.stage_set_id],
        |r| r.get(0),
    )?;
    let rows = stage_files::load(conn, selection.stage_set_id)?;
    if rows.is_empty() {
        return Err(TapectlError::Other(format!(
            "this catalog holds no file table for unit \"{unit_name}\" version {}, and a restore \
             is cut from the tape's slices by it: `tapectl catalog rebuild --from-volume` of a \
             tape that holds this version brings it back. Nothing was read from tape.",
            selection.version
        )));
    }
    let facts = stage_facts(conn, selection.stage_set_id, &rows)?;
    let members = members_of_target(&rows, &unit_name, selection.version, target)?;
    let needed = filetable::slices_of(members.iter().copied(), facts.slice_size);
    let positions: Vec<WritePositionInfo> = selection
        .positions
        .iter()
        .filter(|wp| u64::try_from(wp.slice_number).is_ok_and(|n| needed.contains(&n)))
        .cloned()
        .collect();
    let bytes: u64 = members.iter().map(|m| m.len()).sum();
    let file_size = match target {
        RestoreTarget::Unit { .. } => None,
        RestoreTarget::File { file_path, .. } => {
            let asked = file_path.strip_prefix("./").unwrap_or(file_path);
            let asked = asked.trim_end_matches('/');
            rows.iter()
                .find(|r| r.path == asked)
                .map(|r| i64::try_from(r.size).unwrap_or(i64::MAX))
        }
    };
    Ok(RestorePlan {
        stage_set_id: selection.stage_set_id,
        positions,
        bytes: i64::try_from(bytes).unwrap_or(i64::MAX),
        file_size,
        unheld: selection.unheld.clone(),
    })
}

/// The staging's id map (item 278), as lines: what each user and group
/// number in the restored unit was called by the host that wrote the tape.
/// Shown, never acted on: a restore is by number and no owner is changed by
/// name.
pub fn id_map_lines(map: &[crate::idmap::IdRow]) -> Vec<String> {
    if map.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "owners are restored by number, as the stream has them; the host that wrote them \
         called them:"
            .to_string(),
    ];
    for row in map {
        let kind = match row.kind {
            crate::idmap::IdKind::User => "user",
            crate::idmap::IdKind::Group => "group",
        };
        lines.push(format!(
            "  {kind} {} = {}",
            row.id,
            row.name.as_deref().unwrap_or("(no name)")
        ));
    }
    lines
}

/// The id map of `stage_set_id`, to be shown with the restore (item 278): a
/// restore is by number, and this is what the numbers were called when the
/// stream was written.
fn id_map_of(conn: &Connection, stage_set_id: i64) -> Vec<IdRow> {
    stage_ids::load(conn, stage_set_id).unwrap_or_else(|e| {
        warn!(error = %e, "the staging's id map could not be read");
        Vec::new()
    })
}

/// A restore of one unit or file that ended in an error after tar had
/// extracted part of it still tells what the owner numbers it restored were
/// called (item 278, #594 4-5): an INCOMPLETE restore is the normal end of a
/// range, and its files carry numeric owners all the same. The words go with
/// the error, which is all a failed restore reports (`--json` carries it as
/// the error's text). `restore volume` reports the map per unit itself.
fn with_id_map(e: TapectlError, map: &[IdRow]) -> TapectlError {
    let lines = id_map_lines(map);
    if lines.is_empty() {
        return e;
    }
    let add = |text: String| format!("{text}\n{}", lines.join("\n"));
    match e {
        TapectlError::Other(text) => TapectlError::Other(add(text)),
        TapectlError::Interrupted(text) => TapectlError::Interrupted(add(text)),
        other => other,
    }
}

/// `tar --version`'s first line, for the `restores` row.
fn tar_version_of(config: &Config) -> Option<String> {
    let out = crate::tar::command(&config.tar.binary)
        .arg("--version")
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::to_string)
}

/// Run `plan` against `supply`: read the slices, feed tar the members each
/// holds ([`reader`]), repair what is lost from another copy ([`fill`]),
/// and, for `restore file`, place the one entry.
#[allow(clippy::too_many_arguments)]
fn restore_planned(
    conn: &Connection,
    config: &Config,
    unit_name: &str,
    version: i64,
    plan: &RestorePlan,
    target: RestoreTarget<'_>,
    options: &RestoreOptions,
    scratch: &Path,
    identities: &[AnyIdentity],
    supply: &mut Supply<'_, '_, '_>,
    trace: &mut RestoreTrace,
) -> Result<()> {
    // `restore file` extracts into the scratch directory ([`scratch_dir`],
    // inside the destination or `--scratch`, never $TMPDIR, issue #406) and
    // places the one file. Named in the log first: if this process is
    // killed, that line says where the file may be left.
    let (extract, _scratch) = match target {
        RestoreTarget::Unit { dest_dir } => (PathBuf::from(dest_dir), None),
        RestoreTarget::File { .. } => {
            let guard = make_scratch(scratch)?;
            let extract = scratch.join("extract");
            info!(scratch = %scratch.display(), "the file is extracted here, then placed");
            (extract, Some(guard))
        }
    };
    let rows = stage_files::load(conn, plan.stage_set_id)?;
    let facts = stage_facts(conn, plan.stage_set_id, &rows)?;
    let members = members_of_target(&rows, unit_name, version, target)?;
    // The holes this restore records are the supply's from here on.
    let damage_before = supply.damage.len();
    let job = reader::Job {
        unit_name,
        members: &members,
        slice_size: facts.slice_size,
        compression: facts.compression,
        positions: &plan.positions,
        unheld: &plan.unheld,
        offsets: &facts.offsets,
        identities,
        tar_binary: &config.tar.binary,
        dest: &extract,
        placed_in: matches!(target, RestoreTarget::File { .. })
            .then(|| Path::new(target.destination())),
        repair_of: None,
        overwrite: options.overwrite,
        // `restore unit` without `--overwrite` is refused unless the
        // destination was empty (the preflight), so here it was: tar keeps
        // an old file, the destination's root among them, so the root
        // member's own metadata is applied after tar (ADR-0012 item 303).
        // `--overwrite` is tar's own; `restore file` never touches the root.
        root_metadata: matches!(target, RestoreTarget::Unit { .. }) && !options.overwrite,
        file_check: !options.no_file_check,
    };
    // One warning, before the first slice is read, from what this restore is
    // about to read (a rebuilt catalog on another host does not share the
    // configuration's `slice_size`). `restore_planned` is the one path every
    // restore of a unit, a file or a volume's units goes through.
    if let Some(line) = restore_memory_warning(
        plan.positions
            .iter()
            .map(|wp| wp.size_bytes.max(0) as u64)
            .max()
            .unwrap_or(0),
        facts.compression.is_some(),
        crate::staging::jobs::mem_available(),
    ) {
        progress::say(&line);
    }
    let phase = progress::phase("extract", None);
    phase.item(unit_name.to_string());
    let outcome = reader::run(&job, supply, trace);
    phase.done();
    trace.tar_version = trace
        .tar
        .is_some()
        .then(|| tar_version_of(config))
        .flatten();
    let mut outcome = outcome?;
    trace.files_restored = Some(outcome.restored as i64);
    trace.tar_said = std::mem::take(&mut outcome.tar_said);
    if let RestoreTarget::File { file_path, .. } = target {
        // The one file asked for is the verdict; a hard link's target is
        // there to make it, and is not the operator's.
        let asked = file_path
            .strip_prefix("./")
            .unwrap_or(file_path)
            .trim_end_matches('/');
        outcome.lost.retain(|path, _| path == asked);
    }

    // A destination that filled (review 14 C1, RESTORE.sh's HEIR-3): tar said
    // so, and something is short (or no check ran to say). Not damage: no
    // other copy is asked for, since it would find no more room, and the
    // verdict names the full disk. tar's words alone are never the verdict
    // (invariant 6): a restore the check finds whole stays whole.
    if let Some(line) = full::dest_full_line(&trace.tar_said) {
        if options.no_file_check || !outcome.lost.is_empty() {
            for (path, why) in &outcome.lost {
                progress::log(&format!("not restored: {path} ({why})"));
            }
            let (at, then) = match target {
                RestoreTarget::Unit { .. } => (
                    format!("the destination {}", extract.display()),
                    "run the same command again with --overwrite: the unit is restored again \
                     over what is there",
                ),
                RestoreTarget::File { .. } => (
                    format!(
                        "the disk of {}, where the file is extracted before it is placed,",
                        scratch.display()
                    ),
                    "run the same command again",
                ),
            };
            let fd = full::DestFull {
                at,
                line: line.to_string(),
                lost: outcome.lost.into_iter().collect(),
                unchecked: options.no_file_check,
                left_out: outcome.skipped,
                damage: supply.damage[damage_before..]
                    .iter()
                    .map(supply::Damage::describe)
                    .collect(),
            };
            let text = fd.text(unit_name, version, target.destination(), then);
            trace.dest_full = Some(fd);
            return Err(TapectlError::Other(text));
        }
    }

    // What was lost, and — when a copy of the same version holds the rest —
    // the files filled from it (issue #480, ADR-0012 items 101, 102, 255).
    let holes = supply.damage[damage_before..].to_vec();
    let root_member = outcome.root.take();
    let ex = fill::Extracted {
        root: extract.clone(),
        lost: outcome.lost,
        holes,
        placed_in: matches!(target, RestoreTarget::File { .. })
            .then(|| PathBuf::from(target.destination())),
        overwrite: options.overwrite,
    };
    let ctx = fill::Finish {
        conn,
        config,
        identities,
        unit_name,
        version,
        stage_set_id: plan.stage_set_id,
        rows: &rows,
    };
    let filled = fill::finish(&ctx, supply, &ex)?;
    trace.filled = filled.files;
    // Item 301, for tapectl too (item 347 R1): `--no-file-check` skips the
    // check on disk, not tar's own report of failure. With no check, tar's
    // exit status is the only word on what it made. A run tapectl closed
    // itself at a damaged slice is not tar failing: its lost member is in
    // `lost`, which the repair above filled and checked (item 352, Q55).
    if options.no_file_check && outcome.tar_failed_uncut {
        return Err(tar_failed_unchecked(
            unit_name,
            version,
            target.destination(),
            &trace.tar_said,
        ));
    }
    // The destination's own root, last: the repair's hidden directory and
    // the files it installed have moved the root's times, and the restore
    // is whole (ADR-0012 item 303). The first run's root member, or, when
    // that was lost, the copy's.
    if let Some(member) = root_member.or(filled.root) {
        for line in reader::apply_root(&config.tar.binary, &extract, &member) {
            warn!("tar: {line}");
            progress::log(&format!("tar: {line}"));
            trace.tar_said.push(line);
        }
    }

    // `restore file`: place the one requested entry, inside the recorded
    // span (see `RestoreTarget`).
    if let RestoreTarget::File {
        file_path,
        dest_dir: file_dest,
    } = target
    {
        place_one_entry(&extract, file_path, Path::new(file_dest))?;
        trace.placed = true;
    }
    Ok(())
}

/// The end of a restore under `--no-file-check` whose tar ended with a
/// status other than 0 (ADR-0012 items 301 and 347 R1; not a run tapectl
/// closed itself at a damaged slice, item 352 Q55): INCOMPLETE, in
/// RESTORE.sh's words, with what tar said.
fn tar_failed_unchecked(
    unit_name: &str,
    version: i64,
    destination: &str,
    tar_said: &[String],
) -> TapectlError {
    const SHOWN: usize = 10;
    let mut lines = vec![format!(
        "restore of unit \"{unit_name}\" v{version} into {destination} is INCOMPLETE: tar \
         ended with a status other than 0, and --no-file-check runs no check to say what it \
         restored. Run again without --no-file-check to learn which files are whole."
    )];
    for line in tar_said.iter().take(SHOWN) {
        lines.push(format!("  tar: {line}"));
    }
    if tar_said.len() > SHOWN {
        lines.push(format!(
            "  ... and {} more line(s) from tar (all are in the session log)",
            tar_said.len() - SHOWN
        ));
    }
    TapectlError::Other(lines.join("\n"))
}

/// A writer that, once its inner writer fails, discards everything after
/// and claims it written — so [`read_slice`] keeps reading and hashing a
/// slice to its filemark after its decrypt has stopped.
struct Detachable<W> {
    inner: Option<W>,
}

impl<W: Write> Detachable<W> {
    fn new(inner: W) -> Self {
        Self { inner: Some(inner) }
    }
}

impl<W: Write> Write for Detachable<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(inner) = self.inner.as_mut() {
            if inner.write_all(buf).is_err() {
                self.inner = None;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(inner) = self.inner.as_mut() {
            if inner.flush().is_err() {
                self.inner = None;
            }
        }
        Ok(())
    }
}

/// One unit of a multi-unit restore (issue #398).
#[derive(Debug, Clone)]
pub struct UnitRequest {
    pub unit: String,
    /// The snapshot version; `None` is the newest on the volume.
    pub version: Option<i64>,
    /// Where this unit is restored — its own directory.
    pub dest_dir: String,
}

/// How one unit of a multi-unit restore ended (issue #398).
#[derive(Debug, Clone)]
pub struct UnitOutcome {
    pub unit_name: String,
    pub version: i64,
    pub slices: usize,
    pub destination: String,
    /// `None`: restored (or, in a dry run, would be). `Some`: why not.
    pub error: Option<String>,
    /// `false`: never started — an earlier unit failed under `fail_fast`,
    /// or this is a dry run.
    pub attempted: bool,
    /// Slices of this unit read from another copy (issue #480).
    pub substitutions: Vec<supply::Substitution>,
    /// Files of this unit filled from another copy of its version.
    pub filled: Vec<(String, String)>,
    /// The unit's id map (item 278), as [`RestoreReport::id_map`].
    pub id_map: Vec<IdRow>,
    /// What tar said, repeated.
    pub tar_said: Vec<String>,
    /// As [`RestoreReport::left_out_slices`], for a dry run.
    pub left_out_slices: Vec<i64>,
    pub left_out: Option<String>,
    /// Its destination filled (review 14 C1): the set stopped at it, and the
    /// units after it were not attempted.
    pub dest_full: bool,
    /// The set was stopped at it, by "stop" at a cartridge prompt or by a
    /// signal (review 15 B4a-1): the units after it were not attempted.
    pub halted: bool,
}

/// What a multi-unit restore did, unit by unit, in tape order.
#[derive(Debug)]
pub struct UnitsReport {
    pub volume_label: String,
    pub dry_run: bool,
    pub units: Vec<UnitOutcome>,
    /// A signal came before any unit was begun (r25-delta heir-other-1):
    /// every unit is not attempted, and no unit is the one it stopped at.
    pub stopped_before_any: bool,
}

impl UnitsReport {
    /// Units that failed or never started.
    pub fn failed(&self) -> usize {
        self.units
            .iter()
            .filter(|u| u.error.is_some() || (!self.dry_run && !u.attempted))
            .count()
    }
}

/// Restore several units from one volume in ONE pass over the tape (issue
/// #398) — the disaster-recovery shape, where restoring a whole volume unit
/// by unit paid a drive open, a rewind and a locate per unit.
///
/// Everything that can be refused without the tape is refused for the
/// WHOLE set before the drive is opened: each unit's version, plan and
/// [`preflight`] checks, a unit asked for twice, two units into one
/// directory, and the disk space of the set (per filesystem, the restored
/// units add up and the largest scratch counts once — the units restore one
/// after another, each removing its scratch). Then the drive is opened ONCE,
/// File 0 is corroborated ONCE, and the units are restored in the order
/// their slices lie on the tape, so the head only moves forward ([`TapeStore`]'s
/// cursor, #389). Each unit streams or spools as [`plan_restore`] decides.
///
/// One unit's failure does not stop the others unless `fail_fast`; every
/// unit that was attempted gets its own `restores` row (kind `unit`) under
/// the one contact, whose operation is `restore volume` — the CLI command
/// this is (ADR-0012 2026-10-06 item 23), not N `restore unit`s. The report lists every requested unit in tape order. `Err` is
/// for a refusal before the tape, a drive that will not open, or a tape
/// that is not the volume named.
///
/// With no volume named (`req.from` is `None`) the tape that is loaded names
/// itself by File 0 (issue #435) and the set is planned once it has
/// ([`restore_units_from_loaded_bay`]); a dry run, which opens no drive,
/// cannot know that volume and is refused.
pub fn restore_units(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RestoreSetRequest<'_>,
    drive: RestoreDrive<'_>,
) -> Result<UnitsReport> {
    let Some(volume_label) = req.from else {
        if req.dry_run {
            return Err(no_volume_dry_run("restore volume"));
        }
        return drive.reach(conn, config, Operation::RestoreVolume, |bay, site| {
            restore_units_from_loaded_bay(conn, paths, config, req, bay, site)
        });
    };
    let (requests, every_unit) = req.units.requests(conn, volume_label)?;
    let planned = plan_set(conn, volume_label, &requests, &req.options, every_unit)?;
    if req.dry_run {
        return Ok(UnitsReport {
            volume_label: volume_label.to_string(),
            dry_run: true,
            units: planned.iter().map(|p| p.outcome(None, false)).collect(),
            stopped_before_any: false,
        });
    }
    // The drive, as [`restore`] reaches it: both MAM reads, then the store,
    // once for the whole set.
    drive.reach(conn, config, Operation::RestoreVolume, |bay, site| {
        restore_units_from_bay(
            conn,
            paths,
            config,
            volume_label,
            &planned,
            &req.options,
            req.fail_fast,
            bay,
            site,
        )
    })
}

/// The refusal for `restore volume --dry-run` with no label (issue #435): a
/// dry run opens no drive, and without a label the volume is whatever File 0
/// on the loaded tape says. (`restore unit` asks the catalog for the unit's
/// one holder instead, [`sole_holder`].)
fn no_volume_dry_run(command: &str) -> TapectlError {
    crate::cli::refuse_dry_run(
        command,
        "with no volume named the tape that is loaded names it, which means reading its \
         File 0, and a dry run opens no drive. Name the volume (the label) to preview.",
    )
}

/// The [`UnitRequest`]s for `names`, each restored to `<dest_root>/<name>`
/// — `restore volume`'s layout. The name becomes a path under `dest_root`,
/// so it is held to the unit-name rules (no `..`, no leading `/`) even for
/// a row a rebuilt catalog brought in from tape.
pub fn unit_requests(names: &[String], dest_root: &str) -> Result<Vec<UnitRequest>> {
    names
        .iter()
        .map(|name| {
            crate::naming::validate_unit_name(name)?;
            Ok(UnitRequest {
                unit: name.clone(),
                version: None,
                dest_dir: Path::new(dest_root)
                    .join(name)
                    .to_string_lossy()
                    .into_owned(),
            })
        })
        .collect()
}

/// [`restore_units`] for the tape that is loaded, minus the drive; the
/// multi-unit twin of [`restore_unit_from_loaded_store`], with the same
/// order: File 0 once, the volume found, then the whole set planned and
/// checked ([`plan_units`]), then the one pass over the tape. And the same
/// contact (issue #442): opened before File 0 is read, the volume attached
/// once resolved, closed `failed` by [`refuse_loaded_contact`] on any
/// refusal before the set is restored, and handed on to
/// [`restore_units_in_contact`] when there is none.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_units_from_loaded_store(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    unit_names: &[String],
    dest_root: &str,
    options: &RestoreOptions,
    fail_fast: bool,
    store: &mut dyn Store,
    site: ContactSite<'_>,
) -> Result<UnitsReport> {
    let units = if unit_names.is_empty() {
        UnitSet::Every { dest_root }
    } else {
        UnitSet::Named {
            names: unit_names,
            dest_root,
        }
    };
    let req = RestoreSetRequest {
        options: options.clone(),
        fail_fast,
        ..RestoreSetRequest::new(units)
    };
    restore_units_from_loaded_bay(conn, paths, config, &req, &mut FixedBay(store), site)
}

/// [`restore_units_from_loaded_store`] over a [`Bay`]. The set's units are
/// listed (with none named, every unit held whole, #420) from the volume
/// File 0 names.
fn restore_units_from_loaded_bay(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    req: &RestoreSetRequest<'_>,
    bay: &mut dyn Bay,
    site: ContactSite<'_>,
) -> Result<UnitsReport> {
    let open = site.open_contact(conn, None);
    let (found, primed) = match crate::volume::loaded::identify(conn, bay.store()) {
        Ok((found, peeked)) => (found, peeked.into_file0()),
        Err(e) => return refuse_loaded_contact(conn, open, &site, "volume", e),
    };
    open.record_volume(found.volume_id);
    crate::volume::loaded::announce("restoring from", &found);
    let planned = (|| {
        let (requests, every_unit) = req.units.requests(conn, &found.label)?;
        plan_set(conn, &found.label, &requests, &req.options, every_unit)
    })();
    let planned = match planned {
        Ok(planned) => planned,
        Err(e) => return refuse_loaded_contact(conn, open, &site, "volume", e),
    };
    restore_units_in_contact(
        conn,
        paths,
        config,
        open,
        Some(found.volume_id),
        &found.label,
        &planned,
        &req.options,
        req.fail_fast,
        bay,
        primed,
        &site,
    )
}

/// One unit of a set, planned before the tape ([`plan_units`]).
struct PlannedUnit {
    unit: String,
    version: i64,
    dest_dir: String,
    scratch: PathBuf,
    plan: RestorePlan,
    /// Why the unit could not be planned, when the set was asked for with no
    /// unit named (#573): it is listed as failed, with this, and is never
    /// read. `None` for every unit that has a plan.
    refusal: Option<String>,
}

impl PlannedUnit {
    /// A unit of a default set that could not be planned: nothing of it is
    /// read, and the rest of the set is restored beside it.
    fn refused(req: &UnitRequest, version: i64, why: &TapectlError) -> PlannedUnit {
        PlannedUnit {
            unit: req.unit.clone(),
            version,
            dest_dir: req.dest_dir.clone(),
            scratch: PathBuf::new(),
            plan: RestorePlan {
                stage_set_id: 0,
                positions: Vec::new(),
                bytes: 0,
                file_size: None,
                unheld: Default::default(),
            },
            refusal: Some(why.to_string()),
        }
    }

    fn target(&self) -> RestoreTarget<'_> {
        RestoreTarget::Unit {
            dest_dir: &self.dest_dir,
        }
    }

    fn first_position(&self) -> u32 {
        self.plan
            .positions
            .iter()
            .filter_map(|wp| wp.position.parse().ok())
            .min()
            .unwrap_or(u32::MAX)
    }

    fn outcome(&self, error: Option<String>, attempted: bool) -> UnitOutcome {
        let (error, attempted) = match &self.refusal {
            Some(why) => (Some(why.clone()), false),
            None => (error, attempted),
        };
        UnitOutcome {
            unit_name: self.unit.clone(),
            version: self.version,
            slices: self.plan.positions.len(),
            destination: self.dest_dir.clone(),
            error,
            attempted,
            substitutions: Vec::new(),
            filled: Vec::new(),
            id_map: Vec::new(),
            tar_said: Vec::new(),
            left_out_slices: self.plan.unheld.keys().copied().collect(),
            left_out: self.plan.unheld.values().next().cloned(),
            dest_full: false,
            halted: false,
        }
    }
}

/// [`restore_units`]'s half before the tape: every unit planned and
/// checked, the set's space checked, the units sorted into tape order.
#[cfg(test)]
fn plan_units(
    conn: &Connection,
    _config: &Config,
    volume_label: &str,
    requests: &[UnitRequest],
    options: &RestoreOptions,
) -> Result<Vec<PlannedUnit>> {
    plan_set(conn, volume_label, requests, options, false)
}

/// [`plan_units`], and with `every_unit` (`restore volume` with no unit
/// named, #573) a unit that cannot be planned is not a refusal of the whole
/// command: it is listed as failed, with its reason, and the others are
/// planned and restored. A set the operator named is refused whole, as
/// before: they asked for each of those units.
fn plan_set(
    conn: &Connection,
    volume_label: &str,
    requests: &[UnitRequest],
    options: &RestoreOptions,
    every_unit: bool,
) -> Result<Vec<PlannedUnit>> {
    if requests.is_empty() {
        return Err(TapectlError::Other("no unit to restore".into()));
    }
    let mut seen_units = std::collections::HashSet::new();
    let mut seen_dests = std::collections::HashSet::new();
    for req in requests {
        if !seen_units.insert(req.unit.as_str()) {
            return Err(TapectlError::Other(format!(
                "unit \"{}\" is asked for more than once. Nothing was read from tape.",
                req.unit
            )));
        }
        if !seen_dests.insert(Path::new(&req.dest_dir)) {
            return Err(TapectlError::Other(format!(
                "two units would be restored into the same destination {}: each unit needs its \
                 own. Nothing was read from tape.",
                req.dest_dir
            )));
        }
    }
    // One unit inside another's destination (units `a` and `a/b` restored
    // to DIR/a and DIR/a/b): both are empty when checked, but whichever is
    // restored second would land in a directory the first has filled.
    for outer in requests {
        for inner in requests {
            let (o, i) = (Path::new(&outer.dest_dir), Path::new(&inner.dest_dir));
            if o != i && i.starts_with(o) {
                return Err(TapectlError::Other(format!(
                    "unit \"{}\" would be restored inside unit \"{}\"'s destination ({} is \
                     inside {}). Restore them separately, each to its own --to. Nothing was \
                     read from tape.",
                    inner.unit, outer.unit, inner.dest_dir, outer.dest_dir
                )));
            }
        }
    }

    let mut planned = Vec::with_capacity(requests.len());
    let mut needs = Vec::new();
    for req in requests {
        // Which version a unit that cannot be planned is listed under: the
        // one asked for, else the one selected, else none (0).
        let mut version = req.version.unwrap_or(0);
        let one = (|| -> Result<(PlannedUnit, Option<Vec<SpaceNeed>>)> {
            let unit = queries::get_unit_by_name(conn, &req.unit)?
                .ok_or_else(|| TapectlError::UnitNotFound(req.unit.clone()))?;
            queries::get_tenant_by_id(conn, unit.tenant_id)?
                .ok_or_else(|| TapectlError::Other("tenant not found".into()))?;
            // A version this tape holds only a range of is planned across the
            // cartridges as `restore unit` plans it (item 266, D17): with the
            // others offered it goes on across them, and without them it takes
            // the files this tape holds whole and lists the rest.
            let selection = select(conn, &req.unit, volume_label, req.version)?;
            version = selection.version;
            let target = RestoreTarget::Unit {
                dest_dir: &req.dest_dir,
            };
            let scratch = scratch_dir(Path::new(&req.dest_dir), options.scratch.as_deref());
            let plan = plan_restore(conn, &selection, target)?;
            preflight_checks(target, &scratch, options)?;
            let n = space_needs(Path::new(&req.dest_dir), &scratch, plan.bytes, None);
            Ok((
                PlannedUnit {
                    unit: req.unit.clone(),
                    version: selection.version,
                    dest_dir: req.dest_dir.clone(),
                    scratch,
                    plan,
                    refusal: None,
                },
                n,
            ))
        })();
        match one {
            Ok((unit, n)) => {
                needs.extend(n.into_iter().flatten());
                planned.push(unit);
            }
            // Only a refusal of this unit's plan is listed. A catalog error
            // (the database busy, a failed read) is the command's, with its
            // own exit code.
            Err(e)
                if every_unit
                    && !matches!(
                        e.unwrapped(),
                        TapectlError::Database(_)
                            | TapectlError::CatalogBusy(_)
                            | TapectlError::DatabaseNeedsRepair(_)
                            | TapectlError::Migration(_)
                    ) =>
            {
                warn!(unit = %req.unit, error = %e, "unit cannot be planned, and is listed");
                planned.push(PlannedUnit::refused(req, version, &e));
            }
            Err(e) => return Err(e),
        }
    }
    if options.no_space_check {
        info!("disk space not checked (--no-space-check)");
    } else {
        require_space(
            &needs,
            "Restoring these units one after another keeps every restored unit; no slice is \
             written to disk.",
            false,
        )?;
    }
    // The units that could not be planned come first, in the order asked: they
    // are known before the drive opens, so `--fail-fast` stops before any
    // unit is read, and without it they head the report. The rest follow in
    // tape order.
    planned.sort_by_key(|p| (p.refusal.is_none(), p.first_position()));
    Ok(planned)
}

/// [`restore_units`] minus the tape device: ONE contact, ONE corroboration
/// of File 0, then each planned unit in turn over the same bay, each with its
/// own `restores` row, then ONE health reading.
#[allow(clippy::too_many_arguments)]
fn restore_units_from_bay(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    volume_label: &str,
    planned: &[PlannedUnit],
    options: &RestoreOptions,
    fail_fast: bool,
    bay: &mut dyn Bay,
    site: ContactSite<'_>,
) -> Result<UnitsReport> {
    let volume_id: Option<i64> = queries::volume_id(conn, volume_label)?;
    let open = site.open_contact(conn, volume_id);
    restore_units_in_contact(
        conn,
        paths,
        config,
        open,
        volume_id,
        volume_label,
        planned,
        options,
        fail_fast,
        bay,
        None,
        &site,
    )
}

/// [`restore_units_from_bay`] from the moment its contact is open (issue
/// #442): the one corroboration, each planned unit in turn, the contact's
/// close, the one reading and the phase timings.
#[allow(clippy::too_many_arguments)]
fn restore_units_in_contact(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    open: OpenContact<'_>,
    volume_id: Option<i64>,
    volume_label: &str,
    planned: &[PlannedUnit],
    options: &RestoreOptions,
    fail_fast: bool,
    bay: &mut dyn Bay,
    primed: Option<Vec<u8>>,
    site: &ContactSite<'_>,
) -> Result<UnitsReport> {
    let contact_id = open.id();

    let mut supply = Supply::start(conn, bay, open, volume_id, volume_label, *site);
    supply.prime(primed);
    let corroborated = supply.corroborate_first(volume_label);
    let mut units = Vec::with_capacity(planned.len());
    let mut stopped = false;
    let mut stopped_before_any = false;
    for (i, p) in planned.iter().enumerate() {
        if stopped {
            units.push(p.outcome(None, false));
            continue;
        }
        // r24-delta heir-rust-1 (review 15 Q10): a signal that came after the
        // last unit's last check (tar ending, the disk check, the root's
        // metadata) let that unit finish; the set stops here, before this
        // unit is begun, and the report names the unit it stopped at. A
        // signal before ANY unit was begun (while the drive loaded, or the
        // corroboration read File 0) stops it too, before the first, which
        // is not attempted either (r25-delta heir-other-1): it would only fail
        // at its first check, an empty directory and a failed row named a
        // partial restore.
        if crate::signal::is_interrupted() {
            match units.iter_mut().rev().find(|u| u.attempted) {
                Some(last) => last.halted = true,
                None => stopped_before_any = true,
            }
            stopped = true;
            units.push(p.outcome(None, false));
            continue;
        }
        // Planned to a refusal (#573): listed, never read.
        if p.refusal.is_some() {
            warn!(unit = %p.unit, "unit not restored: it could not be planned");
            units.push(p.outcome(None, false));
            stopped = fail_fast;
            continue;
        }
        let started_at = restore_record::now_sqlite();
        let mut trace = RestoreTrace::default();
        let substitutions_before = supply.substitutions.len();
        let r = match &corroborated {
            // The wrong tape: every unit is refused for the same reason.
            Err(e) => Err(TapectlError::Other(e.to_string())),
            Ok(()) => {
                supply.set_subject(format!("unit \"{}\" v{}", p.unit, p.version));
                restore_planned_unit(conn, paths, config, p, options, &mut supply, &mut trace)
            }
        };
        match &r {
            Ok(()) => info!(unit = %p.unit, volume = volume_label, "unit restored"),
            Err(e) => warn!(unit = %p.unit, error = %e, "unit not restored"),
        }
        // A destination that filled stops the set at this unit, as RESTORE.sh
        // does (review 14 C1): every unit after it would find no room either.
        // Its way on is the command for this unit and the ones after it, never
        // the whole set's (C2).
        let filled_up = trace.dest_full.take().filter(|_| r.is_err());
        // Review 15 B4a-1 (ADR-0012 item 365, Q10): an operator's "stop" at a
        // cartridge prompt, or a signal, ends the SET here. The prompt released
        // the drive, so no later unit has a cartridge to read from; and the
        // signal flag stays set, so each later unit would only fail at its
        // first check. The units after it are not attempted, as --fail-fast
        // leaves them.
        let halted = r.is_err() && (supply.nothing_loaded() || crate::signal::is_interrupted());
        if r.is_err() && (fail_fast || filled_up.is_some() || halted) {
            stopped = true;
        }
        let error = match &filled_up {
            Some(fd) => {
                let mut names = vec![p.unit.as_str()];
                names.extend(planned[i + 1..].iter().map(|q| q.unit.as_str()));
                let command = full::units_command(
                    volume_label,
                    &names,
                    &full::set_root(&p.dest_dir, &p.unit),
                );
                let after = if names.len() > 1 {
                    ", and the unit(s) after it, which this run did not begin"
                } else {
                    ""
                };
                Some(fd.text(
                    &p.unit,
                    p.version,
                    &p.dest_dir,
                    &format!(
                        "continue with `{command}` (add the --device and --key this run was \
                         given): it restores unit \"{}\" again over what is there{after}",
                        p.unit
                    ),
                ))
            }
            None => r.err().map(|e| e.to_string()),
        };
        // The row says what the report says.
        record_restore(
            conn,
            RecordAt {
                contact_id,
                volume_id,
                volume_label,
                started_at: &started_at,
            },
            &p.unit,
            p.version,
            p.target(),
            error.clone().map(TapectlError::Other).as_ref(),
            &trace,
        );
        let mut outcome = p.outcome(error, true);
        outcome.dest_full = filled_up.is_some();
        outcome.halted = halted && filled_up.is_none();
        outcome.substitutions = supply.substitutions[substitutions_before..].to_vec();
        outcome.filled = trace.filled.clone();
        outcome.tar_said = trace.tar_said.clone();
        outcome.id_map = id_map_of(conn, p.plan.stage_set_id);
        units.push(outcome);
    }

    let failed = units
        .iter()
        .filter(|u| u.error.is_some() || !u.attempted)
        .count();
    let detail = (failed > 0)
        .then(|| TapectlError::Other(format!("{failed} of {} units not restored", units.len())));
    // The last cartridge's contact closes with the set's outcome and takes
    // its one health reading; a swap closed the earlier ones. A set with no
    // unit failed still fails when its one corroboration did (an empty plan
    // on the wrong tape), and its contact closes `failed` with that reason,
    // never `ok` (issue #650 D8).
    supply.finish(detail.as_ref().or(corroborated.as_ref().err()));
    if let Some(id) = volume_id {
        crate::db::phase_timings::record_drained(
            conn,
            "restore volume",
            crate::db::phase_timings::Subject::Volume(id),
        );
    }
    corroborated?;
    Ok(UnitsReport {
        volume_label: volume_label.to_string(),
        dry_run: false,
        units,
        stopped_before_any,
    })
}

/// One unit of a set, after the contact was corroborated.
fn restore_planned_unit(
    conn: &Connection,
    paths: &TapectlPaths,
    config: &Config,
    p: &PlannedUnit,
    options: &RestoreOptions,
    supply: &mut Supply<'_, '_, '_>,
    trace: &mut RestoreTrace,
) -> Result<()> {
    let unit = queries::get_unit_by_name(conn, &p.unit)?
        .ok_or_else(|| TapectlError::UnitNotFound(p.unit.clone()))?;
    let tenant = queries::get_tenant_by_id(conn, unit.tenant_id)?
        .ok_or_else(|| TapectlError::Other("tenant not found".into()))?;
    let loaded = load_identities(conn, paths, &tenant, &options.keys)?;
    restore_planned(
        conn,
        config,
        &p.unit,
        p.version,
        &p.plan,
        p.target(),
        options,
        &p.scratch,
        &loaded.identities,
        supply,
        trace,
    )
    .map_err(|e| name_keys_given(e, &options.keys, &loaded))
}

/// Move the one entry `file_path` out of the extract at `extracted` into
/// `dest_dir` — `restore file`'s placing step.
///
/// `symlink_metadata`, not `exists()`: a unit may legitimately contain a
/// symlink pointing outside itself, and `exists()` follows the link, so a
/// dangling one was reported as "not found in restored unit" when it had in
/// fact been restored correctly by tar.
///
/// A rename when the scratch directory and `dest_dir` share a filesystem —
/// the default, scratch inside `--to` — so a large file is never written
/// twice (issue #406's space check counts on it); a copy otherwise.
fn place_one_entry(extracted: &Path, file_path: &str, dest_dir: &Path) -> Result<()> {
    let source_file = extracted.join(crate::volume::index::on_disk(file_path));
    let meta = fs::symlink_metadata(&source_file).map_err(|_| {
        TapectlError::Other(format!("file \"{file_path}\" not found in restored unit"))
    })?;

    let dest = placed_path(dest_dir, file_path);
    fs::create_dir_all(dest_dir)?;
    // A folder is never renamed into place; anything else is, and copied
    // where the rename is refused.
    let renamed = if meta.is_dir() {
        Err(None)
    } else {
        fs::rename(&source_file, &dest).map_err(Some)
    };
    if let Err(why) = renamed {
        // Review 16 RR-4: each said once, on stderr and in the session log.
        // What the copy could not be given, then what no copy carries. A
        // symbolic link has neither an ACL nor a mode of its own to lose.
        for line in place_restored_entry(&source_file, &meta, &dest)? {
            progress::say(&format!("warning: {file_path}: {line}"));
        }
        if !meta.is_symlink() {
            progress::say(&format!(
                "warning: {file_path}: {}",
                copied_into_place(why.as_ref())
            ));
        }
    }

    info!(file = file_path, dest = %crate::volume::index::escape_os(dest.as_os_str()), "file restored");
    Ok(())
}

/// What a copy does not carry (review 16 RR-4): it keeps the content, the
/// mode, the time and, where the process may set one, the owner; nothing
/// else tar restored crosses.
const A_COPY_CARRIES_NO: &str = "its extended attributes and its ACL are not carried across, \
     and a file that had an ACL keeps the ACL's mask as its group permission";

/// What `restore file` says when the file was copied into place and not
/// renamed (review 16 RR-4), by why the rename was refused: the scratch
/// directory on another filesystem than the destination (`EXDEV`, with the
/// way to keep what a copy loses), or whatever else the rename said.
fn copied_into_place(why: Option<&std::io::Error>) -> String {
    match why {
        Some(e) if e.raw_os_error() == Some(nix::libc::EXDEV) => format!(
            "the scratch directory is on another filesystem than the destination, so the \
             file was copied into place: {A_COPY_CARRIES_NO}. To keep them, restore it again \
             with --overwrite (the file is there now), and without --scratch or with --scratch \
             on the destination's filesystem."
        ),
        Some(e) => format!(
            "it could not be moved into place ({e}), so it was copied: {A_COPY_CARRIES_NO}."
        ),
        None => format!("it was copied into place: {A_COPY_CARRIES_NO}."),
    }
}

/// Put one restored entry at `dest`, preserving what it *is*.
///
/// Split out of a file restore so the symlink rule is reachable without a
/// tape: everything around it needs a whole `restore` first, which made this the
/// one restore behaviour no test could exercise.
///
/// `fs::copy` follows symlinks and writes the *target's* bytes, so
/// `restore file` turned a symlink into a plain file while `restore unit` —
/// which lets tar do the extraction — preserved it. Same archive, same entry,
/// two different results depending on which command the operator reached for.
///
/// Returns what the copy could not be given of the entry's owner, mode and
/// time ([`keep_owner_and_time`]), for the caller to say: the entry is in
/// place either way.
fn place_restored_entry(source: &Path, meta: &fs::Metadata, dest: &Path) -> Result<Vec<String>> {
    let mut not_kept = Vec::new();
    if meta.is_symlink() {
        let target = fs::read_link(source)?;
        // `symlink()` refuses an existing path, and `fs::copy` (the non-symlink
        // arm) silently overwrites — so remove first to keep both arms behaving
        // the same way rather than making symlinks the one case that errors.
        if fs::symlink_metadata(dest).is_ok() {
            fs::remove_file(dest)?;
        }
        std::os::unix::fs::symlink(&target, dest)?;
        not_kept = keep_owner_and_time(meta, dest);
    } else if meta.is_file() {
        // Review 15 #45 (B4a-4): `fs::copy` opens `dest` and follows a
        // symlink there; remove what is at the name first, as the symlink arm
        // does and as tar's `--overwrite` does (the preflight lets `dest`
        // exist only under `--overwrite`).
        if fs::symlink_metadata(dest).is_ok() {
            fs::remove_file(dest)?;
        }
        fs::copy(source, dest)?;
        not_kept = keep_owner_and_time(meta, dest);
    } else if meta.is_dir() {
        fs::copy(source, dest)?;
    } else {
        // A FIFO, a device or a socket: `fs::copy` would open it, and a
        // FIFO's open waits for a writer for ever. Refused before any open.
        return Err(TapectlError::Other(format!(
            "cannot place {}: the restored entry is not a regular file or a symlink, and it \
             could not be moved into place (the scratch directory is on another filesystem). \
             Restore it with --scratch on the destination's filesystem, or without --scratch.",
            crate::volume::index::escape_os(dest.as_os_str())
        )));
    }
    Ok(not_kept)
}

/// Give the copy at `dest` the owner and the modification time of the entry
/// tar restored, `meta` (review 16 RR-4): the owner where the process may set
/// one, as tar does, then the mode again, since a chown can clear bits, then
/// the time. Never through a symbolic link: a link gets its own owner and
/// time.
///
/// Never an error: the entry is in place, and a restore whose file is there
/// does not fail on what could not be set on it. Each thing that could not
/// be set is returned, in words, for the caller to say as a warning. One
/// case says nothing, as tar says nothing of it: a user who is not root
/// cannot give a file away (`EPERM`), and its files come back as its own.
fn keep_owner_and_time(meta: &fs::Metadata, dest: &Path) -> Vec<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mut not_kept = Vec::new();
    let owned_as_recorded = fs::symlink_metadata(dest)
        .is_ok_and(|now| (now.uid(), now.gid()) == (meta.uid(), meta.gid()));
    if !owned_as_recorded {
        if let Err(e) = std::os::unix::fs::lchown(dest, Some(meta.uid()), Some(meta.gid())) {
            let not_ours_to_give =
                e.raw_os_error() == Some(nix::libc::EPERM) && !nix::unistd::geteuid().is_root();
            if !not_ours_to_give {
                not_kept.push(format!(
                    "the copy's owner could not be set to {}:{}: {e}",
                    meta.uid(),
                    meta.gid()
                ));
            }
        }
    }
    if !meta.is_symlink() {
        let mode = meta.mode() & 0o7777;
        if let Err(e) = fs::set_permissions(dest, fs::Permissions::from_mode(mode)) {
            not_kept.push(format!("the copy's mode could not be set to {mode:o}: {e}"));
        }
    }
    let time = |secs: i64, nanos: i64| nix::sys::time::TimeSpec::new(secs, nanos);
    if let Err(e) = nix::sys::stat::utimensat(
        None,
        dest,
        &time(meta.atime(), meta.atime_nsec()),
        &time(meta.mtime(), meta.mtime_nsec()),
        nix::sys::stat::UtimensatFlags::NoFollowSymlink,
    ) {
        not_kept.push(format!(
            "the copy's modification time could not be set: {}",
            std::io::Error::from_raw_os_error(e as i32)
        ));
    }
    not_kept
}

#[derive(Debug)]
pub struct RestoreReport {
    pub unit_name: String,
    pub volume_label: String,
    /// The snapshot version restored (or that would be) — the newest on the
    /// volume unless `--version` named one (issue #315).
    pub version: i64,
    pub slices: usize,
    pub destination: String,
    pub dry_run: bool,
    #[allow(dead_code)]
    pub success: bool,
    /// Slices read from another copy because the volume's own was damaged
    /// (ADR-0012 item 101, issue #480).
    pub substitutions: Vec<supply::Substitution>,
    /// Files that came back damaged or missing and were filled from another
    /// copy of the same version (item 102): the path, and where from.
    pub filled: Vec<(String, String)>,
    /// The staging's id map (item 278): what each user and group number in
    /// the unit was called by the host that wrote it. Shown, never acted on:
    /// a restore is by number and no owner is changed by name.
    pub id_map: Vec<IdRow>,
    /// What tar said, repeated (it is never the verdict, invariant 6).
    pub tar_said: Vec<String>,
    /// The slices of the version no live volume holds (a dry run's word for
    /// what a real restore would leave out and list), and the words that say
    /// where the catalog last saw them. Empty for a version a live volume
    /// holds whole.
    pub left_out_slices: Vec<i64>,
    pub left_out: Option<String>,
}

/// One slice of the selected version, as restore reads it off the volume.
#[derive(Debug, Clone)]
pub struct WritePositionInfo {
    /// The stage set this slice belongs to — one stage set is one snapshot
    /// version's complete tar stream, cut into slices (issue #315).
    pub stage_set_id: i64,
    /// The volume `position` is a tape file of.
    pub volume_id: i64,
    pub slice_number: i64,
    /// `write_positions.position` — the tape file number, not the slice
    /// number.
    pub position: String,
    pub sha256_plain: String,
    pub sha256_encrypted: String,
    pub encrypted_bytes: i64,
    /// The slice's cut: its length before compression and encryption.
    pub size_bytes: i64,
}

/// Exactly ONE snapshot version of a unit on one volume, and its slices —
/// what `restore unit` / `restore file` read (issue #315).
#[derive(Debug, Clone)]
pub struct RestoreSelection {
    /// `snapshots.version` of the selected stage set.
    pub version: i64,
    pub stage_set_id: i64,
    /// Every version of this unit with written slices on this volume,
    /// ascending — what a refusal names, and what an operator can pass to
    /// `--version`.
    pub versions_on_volume: Vec<i64>,
    /// The selected stage set's slices, in slice order. For a version this
    /// volume holds whole, all on it, in tape order. For one it holds a
    /// range of (#478), every slice of the version, each with the volume it
    /// is read from ([`WritePositionInfo::volume_id`]): this volume's range
    /// first, then the other cartridges in slice order ([`span`]).
    pub positions: Vec<WritePositionInfo>,
    /// The slices of the version no live volume holds (D17, item 266; only
    /// a version this volume holds a range of has any), each with the words
    /// that say so and where the catalog last saw it. They are not in
    /// `positions`: the files in them are left out and listed.
    pub unheld: std::collections::BTreeMap<i64, String>,
}

/// Select the ONE snapshot version of `unit_name` to restore from
/// `volume_label`, and return its slices (issue #315).
///
/// A volume can carry the same unit in several snapshot versions — every
/// staged stage set rides the same write — and the query this replaced had
/// no version filter at all: it returned every version's slices, each was
/// decrypted into the one stream, and a later version's slice N
/// was mixed into an earlier one's. RESTORE.sh had already
/// been fixed for the same defect (`AWK_SELECT_VERSION`, issue #131); this
/// applies the SAME rule so the two restore paths cannot disagree:
///
/// - **`version: None`** — the highest `snapshots.version` of the unit that
///   has written slices on this volume (AWK: the `[[units]]` block with the
///   greatest `snapshot_version`).
/// - **`version: Some(n)`** — exactly version `n` (AWK: `want`). A version
///   not on the volume is REFUSED, naming the versions that are; AWK prints
///   nothing in that case and RESTORE.sh reports it.
/// - No snapshot-status filter, as AWK has none: a superseded or reclaimable
///   version that is physically on the tape stays restorable.
///
/// **Two stage sets of one version on one volume** come of a compaction: a
/// version staged for one tape and staged again for another, both tapes read
/// back (`compact-read`) and written to one volume. One is picked: a set the
/// volume holds whole before one it holds a range of, then the highest
/// `stage_sets.id`. Each stage set is a complete archive of the same
/// snapshot, so either is a correct restore, and mixing them is the one
/// wrong answer. RESTORE.sh (`choose_units`) takes ONE set too, the highest
/// `stage_set_id`, and does not look at which is whole: where the later one
/// is a range it asks for the tapes that hold the rest.
///
/// **A version this volume holds a range of** (#478, `volume-format-v3.md`
/// §5.3) is named on the tape as a cut one is, and is then planned across
/// cartridges ([`span::plan_across`]): the positions returned are every slice
/// of the version a live volume holds, from the fewest cartridges in slice
/// order, and the slices no live volume holds are listed in
/// [`RestoreSelection::unheld`] (item 266, D17: the restore takes what the
/// live holders give whole and lists the rest). A version held
/// whole costs the statements it did in 1.6.0 (`catalog_budget`'s
/// `RestoreSelect`).
pub fn select_write_positions(
    conn: &Connection,
    unit_name: &str,
    volume_label: &str,
    want: Option<i64>,
) -> Result<RestoreSelection> {
    select(conn, unit_name, volume_label, want)
}

/// The volume `restore unit --dry-run` previews when no `--from` names one
/// (ADR-0012 item 220). The real restore reads the loaded tape's File 0 to
/// learn its volume; a dry run opens no drive, so it asks the catalog, and
/// the one in-service volume (`coverage::in_service`, where audit's
/// `read-slices --from` also looks) that holds the unit is the answer: one
/// holding a version whole, or slice 1 of a version held across cartridges
/// (where a restore of it starts). `version` narrows it to that version.
///
/// Several holders are refused, each named with its versions, for `--from`
/// to pick one; none is refused too. One statement after the unit's own
/// lookup, and it is not on any real restore's path.
pub fn sole_holder(conn: &Connection, unit_name: &str, version: Option<i64>) -> Result<String> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;
    let mut stmt = conn.prepare(&format!(
        "SELECT v.label, s.version FROM writes w
           JOIN stage_sets ss ON ss.id = w.stage_set_id
           JOIN snapshots s ON s.id = ss.snapshot_id
           JOIN volumes v ON v.id = w.volume_id
          WHERE s.unit_id = ?1 AND (?2 IS NULL OR s.version = ?2) AND {}
            AND {holds_w}
            AND EXISTS (SELECT 1 FROM write_positions wp
                          JOIN stage_slices sl ON sl.id = wp.stage_slice_id
                         WHERE wp.write_id = w.id AND wp.status = 'written'
                           AND (w.status = 'completed' OR sl.slice_number = 1))
          ORDER BY v.label, s.version",
        crate::policy::coverage::in_service("v"),
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let rows = stmt
        .query_map(params![unit.id, version], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut holders: std::collections::BTreeMap<String, Vec<i64>> = Default::default();
    for (label, v) in rows {
        let versions = holders.entry(label).or_default();
        if !versions.contains(&v) {
            versions.push(v);
        }
    }
    let which = match version {
        Some(v) => format!("\"{unit_name}\" v{v}"),
        None => format!("\"{unit_name}\""),
    };
    match holders.len() {
        1 => Ok(holders.into_keys().next().expect("one holder")),
        0 => Err(TapectlError::Other(format!(
            "no volume in service holds {which}, so there is nothing to preview; `tapectl \
             catalog locate {unit_name}` lists every copy"
        ))),
        n => {
            let listed: Vec<String> = holders
                .iter()
                .map(|(label, versions)| {
                    let vs: Vec<String> = versions.iter().map(|v| format!("v{v}")).collect();
                    format!("{label} ({})", vs.join(", "))
                })
                .collect();
            Err(TapectlError::Other(format!(
                "{n} volumes hold {which}: {}. A dry run opens no drive, so it cannot read \
                 which one is loaded: name one with --from to preview the restore from it",
                listed.join(", ")
            )))
        }
    }
}

/// [`select_write_positions`].
fn select(
    conn: &Connection,
    unit_name: &str,
    volume_label: &str,
    want: Option<i64>,
) -> Result<RestoreSelection> {
    let unit = queries::get_unit_by_name(conn, unit_name)?
        .ok_or_else(|| TapectlError::UnitNotFound(unit_name.to_string()))?;

    // Every (version, stage set) of this unit on this volume whose write is
    // a copy here (`completed`, with written slices) or a range of a version
    // held across cartridges (#478, `range`, with written slices). Newest
    // version first; within one, a set held whole before a range, then the
    // later stage set. The version is picked as RESTORE.sh picks it (the
    // newest on the tape, or `--version`), a range of it is read across
    // cartridges (`volume-format-v3.md` §5.3). A set the tape was planned to
    // take and did not (ADR-0012 item 288) has no row.
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT s.version, ss.id, w.status, v.ended_after, v.status,
                w.status = 'completed'
         FROM writes w
         JOIN stage_sets ss ON ss.id = w.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN volumes v ON v.id = w.volume_id
         WHERE s.unit_id = ?1 AND v.label = ?2
           AND {holds_w}
           AND EXISTS (SELECT 1 FROM write_positions wp
                        WHERE wp.write_id = w.id AND wp.status = 'written')
         ORDER BY s.version DESC, w.status = 'completed' DESC, ss.id DESC",
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let candidates = stmt
        .query_map(params![unit.id, volume_label], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if candidates.is_empty() {
        // Review 15 #39 (X4-2): a label the catalog does not know is
        // `VolumeNotFound`, with its did-you-mean, not "no data on it". Asked
        // only here, on the refusal, so a restore's statements stay as many.
        if queries::volume_id(conn, volume_label)?.is_none() {
            return Err(TapectlError::VolumeNotFound(volume_label.to_string()));
        }
        return Err(TapectlError::Other(format!(
            "no data for unit \"{unit_name}\" on volume \"{volume_label}\""
        )));
    }
    // Review 15 #39 (X4-5): an erased volume keeps its `writes` rows, but its
    // bytes are gone; refused here, before any drive, so a dry run does not
    // say "would restore" a tape that holds nothing.
    if candidates
        .iter()
        .any(|c| crate::policy::coverage::status_is_erased(&c.4))
    {
        return Err(erased_volume(volume_label));
    }
    let candidates: Vec<(i64, i64, String, Option<i64>)> = candidates
        .into_iter()
        .map(|(v, set, status, ended, _)| (v, set, status, ended))
        .collect();

    // The versions this volume holds whole: what `--version` may name.
    let mut versions_on_volume: Vec<i64> = candidates
        .iter()
        .filter(|(_, _, status, _)| status == "completed")
        .map(|(v, _, _, _)| *v)
        .collect();
    versions_on_volume.sort_unstable();
    versions_on_volume.dedup();

    // `candidates` is ordered newest-first, so the first match is the pick.
    let picked = match want {
        None => candidates.first(),
        Some(want) => candidates.iter().find(|(v, _, _, _)| *v == want),
    };
    let Some((version, stage_set_id, status, ended_after)) = picked else {
        let listed: Vec<String> = versions_on_volume.iter().map(i64::to_string).collect();
        let mut ranges: Vec<String> = candidates
            .iter()
            .filter(|(_, _, status, _)| status == "range")
            .map(|(v, _, _, _)| v.to_string())
            .collect();
        ranges.dedup();
        return Err(TapectlError::Other(format!(
            "unit \"{unit_name}\" has no version {} on volume \"{volume_label}\"; \
             version(s) on it: {}{} — pass one of those with --version",
            want.unwrap_or_default(),
            if listed.is_empty() {
                "none whole".to_string()
            } else {
                listed.join(", ")
            },
            if ranges.is_empty() {
                String::new()
            } else {
                format!(
                    "; a range of version(s) {}, held across cartridges",
                    ranges.join(", ")
                )
            },
        )));
    };
    let (version, stage_set_id, ended_after) = (*version, *stage_set_id, *ended_after);
    let positions = get_write_positions(conn, stage_set_id, volume_label)?;
    // R3 (`volume-format-v3.md` §5.1): nothing past where the tape ended is
    // read. A completed write holds every slice at or before it by
    // construction (confirm, rebuild and adoption all split the rows so, and
    // `audit` names a catalog that does not); refused here rather than read
    // past the seal if one ever does not.
    if let Some((k, wp)) = ended_after.and_then(|k| {
        positions
            .iter()
            .find(|wp| wp.position.parse::<i64>().map_or(true, |p| p > k))
            .map(|wp| (k, wp))
    }) {
        return Err(TapectlError::Other(format!(
            "unit \"{unit_name}\" version {version}: the catalog records its slice {} at tape \
             file {} of volume \"{volume_label}\", but that tape ended after file {k} (its \
             seal says so). The catalog disagrees with the tape; `tapectl audit` names the \
             rows. Nothing was read from tape.",
            wp.slice_number, wp.position
        )));
    }
    let (positions, unheld) = if status == "range" {
        let planned = span::plan_across(
            conn,
            unit_name,
            version,
            stage_set_id,
            volume_label,
            positions,
        )?;
        (planned.positions, planned.unheld)
    } else {
        (positions, Default::default())
    };
    Ok(RestoreSelection {
        version,
        stage_set_id,
        versions_on_volume,
        positions,
        unheld,
    })
}

/// The refusal of a restore from a volume the catalog records as erased
/// (review 15 #39, X4-5): its rows remain, its bytes do not.
fn erased_volume(volume_label: &str) -> TapectlError {
    TapectlError::Other(format!(
        "volume \"{volume_label}\" was erased; its bytes are gone. Restore from another \
         copy (`tapectl catalog locate <unit>` lists them). Nothing was read from tape."
    ))
}

/// Every unit with a live copy on `volume_label` — written slices of a
/// completed write or a range (item 266), the predicate
/// [`select_write_positions`] reads by, so
/// each unit named is one `restore unit --from <label>` would accept — in
/// the order its first slice lies on the tape. `restore volume`'s default
/// set (ADR-0012 2026-10-06 item 23, issue #398).
///
/// Not gated on the volume's condition, nor on a retired status: a
/// quarantined or retired tape can be the only copy left, and reading it is
/// the operator's call, exactly as with `restore unit`. Refused when the
/// catalog has no such volume (`VolumeNotFound`), when it was erased (its
/// bytes are gone, review 15 #39), or when nothing is on it, so an empty set
/// never reaches the drive.
pub fn units_on_volume(conn: &Connection, volume_label: &str) -> Result<Vec<String>> {
    // Review 15 #39 (X4-2, X4-5): an unknown label is `VolumeNotFound`, and
    // an erased volume, whose bytes are gone, is refused before the drive.
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM volumes WHERE label = ?1",
            params![volume_label],
            |r| r.get(0),
        )
        .optional()?;
    match status.as_deref() {
        None => return Err(TapectlError::VolumeNotFound(volume_label.to_string())),
        Some(s) if crate::policy::coverage::status_is_erased(s) => {
            return Err(erased_volume(volume_label))
        }
        Some(_) => {}
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT u.name, MIN(CAST(wp.position AS INTEGER)) AS first
         FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         JOIN stage_slices sl ON sl.id = wp.stage_slice_id
         JOIN stage_sets ss ON ss.id = sl.stage_set_id
         JOIN snapshots s ON s.id = ss.snapshot_id
         JOIN units u ON u.id = s.unit_id
         JOIN volumes v ON v.id = w.volume_id
         WHERE v.label = ?1 AND {holds_w} AND wp.status = 'written'
         GROUP BY u.id
         ORDER BY first, u.name",
        holds_w = crate::policy::coverage::holds_slices("w")
    ))?;
    let names = stmt
        .query_map(params![volume_label], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if names.is_empty() {
        return Err(TapectlError::Other(format!(
            "volume \"{volume_label}\" holds no unit with written slices. Nothing was read \
             from tape."
        )));
    }
    Ok(names)
}

/// The written slices of ONE stage set on one volume, in tape order: of its
/// completed write, or of its range (#478; a volume holds at most one write
/// of a stage set, `UNIQUE(stage_set_id, volume_id)`).
///
/// Tape order is slice order on every tape tapectl writes (a unit's slices
/// are laid out contiguously, in `slice_number` order), so this is the order
/// restore always read them in. It is spelled as tape order anyway, with
/// `CAST` because `position` is TEXT, because that is what keeps restore
/// one forward pass over the tape (issue #389): `TapeStore` spaces forward
/// to a file ahead of the head and rewinds for one behind it.
fn get_write_positions(
    conn: &Connection,
    stage_set_id: i64,
    volume_label: &str,
) -> Result<Vec<WritePositionInfo>> {
    let mut stmt = conn.prepare(
        &format!("SELECT sl.slice_number, wp.position, sl.sha256_plain, sl.sha256_encrypted, sl.encrypted_bytes,
                sl.stage_set_id, v.id, sl.size_bytes
         FROM write_positions wp
         JOIN writes w ON w.id = wp.write_id
         JOIN stage_slices sl ON sl.id = wp.stage_slice_id
         JOIN volumes v ON v.id = w.volume_id
         WHERE sl.stage_set_id = ?1 AND v.label = ?2 AND {holds_w}
           AND wp.status = 'written'
         ORDER BY CAST(wp.position AS INTEGER), sl.slice_number", holds_w = crate::policy::coverage::holds_slices("w")),
    )?;

    let rows = stmt
        .query_map(params![stage_set_id, volume_label], |row| {
            Ok(WritePositionInfo {
                slice_number: row.get(0)?,
                position: row.get(1)?,
                sha256_plain: row.get(2)?,
                sha256_encrypted: row.get(3)?,
                encrypted_bytes: row.get(4)?,
                stage_set_id: row.get(5)?,
                volume_id: row.get(6)?,
                size_bytes: row.get(7)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(rows)
}

#[cfg(test)]
mod tests {
    //! Tests for the H9 fix (issue #85): `read_slice` (once `restore_one_slice`) must behave
    //! equivalently to the old whole-buffer `tape.read_file()` +
    //! `read_to_end` pair it replaces in `restore_unit`'s slice loop, while
    //! never holding a whole encrypted slice or its decrypted plaintext in
    //! RAM. Mirrors the #35/#84 test suites' shape (`src/staging/mod.rs`,
    //! `src/staging/validate.rs`): round-trip, corruption detection,
    //! multi-chunk streaming, plus (specific to restore) trial-decryption
    //! order-independence. `MemStore::read_file` does a single whole-buffer
    //! `write_all`, so the restore-level tests alone never exercise a
    //! padding boundary that falls mid-write across several pushes the way
    //! a real tape read (`read_file_streaming`) does; `TruncatingWriter`'s
    //! own boundary-crossing tests (moved to `crate::util`, issue #86 —
    //! it's now shared with `store.rs` and `volume/write.rs` too) cover that
    //! directly.
    use super::*;

    /// #571: the figure is one slice, doubled when compressed.
    #[test]
    fn the_restore_memory_figure_is_one_slice_and_twice_that_compressed() {
        assert_eq!(restore_memory_figure(1 << 30, false), 1 << 30);
        assert_eq!(restore_memory_figure(1 << 30, true), 2 << 30);
        assert_eq!(restore_memory_figure(u64::MAX, true), u64::MAX);
    }

    /// #571: below, at and above the boundary, both ways, and with no
    /// reading of the host's memory. Pure: nothing here reads the host.
    #[test]
    fn the_restore_memory_warning_is_given_only_above_what_is_available() {
        const G: u64 = 1 << 30;
        // Uncompressed: the figure is the slice.
        assert_eq!(restore_memory_warning(G, false, Some(G + 1)), None);
        assert_eq!(
            restore_memory_warning(G, false, Some(G)),
            None,
            "at the line"
        );
        let w = restore_memory_warning(G, false, Some(G - 1)).expect("one byte short warns");
        assert!(w.starts_with("warning: "), "{w}");
        for want in [
            "1.0 GiB",
            "in memory at once (one whole slice)",
            "MemAvailable",
        ] {
            assert!(w.contains(want), "{want}: {w}");
        }
        assert!(!w.contains("frame"), "uncompressed holds no frame: {w}");
        // Compressed: the figure is the slice's frame and its cut.
        assert_eq!(
            restore_memory_warning(G, true, Some(2 * G)),
            None,
            "at the line"
        );
        assert_eq!(restore_memory_warning(G, true, Some(3 * G)), None);
        let w = restore_memory_warning(G, true, Some(2 * G - 1)).expect("one byte short warns");
        for want in ["2.0 GiB", "its compressed frame beside it"] {
            assert!(w.contains(want), "{want}: {w}");
        }
        // 1.5 GiB is enough for an uncompressed slice and not a compressed one.
        assert_eq!(restore_memory_warning(G, false, Some(G + G / 2)), None);
        assert!(restore_memory_warning(G, true, Some(G + G / 2)).is_some());
        // The host does not say: no warning.
        assert_eq!(restore_memory_warning(u64::MAX, true, None), None);
    }
    use crate::store::{MemStore, TapeStore};
    use crate::tape::contact::Medium;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;
    use tempfile::TempDir;

    /// The `ContactSite` a `MemStore` test has: no configured backend, the
    /// honest description of a machine with no drive at all (ADR-0005's DR
    /// shape). Nothing here opens the device path: with no backend the
    /// contact asks no drive who it is (issue #314).
    fn site(operation: Operation) -> ContactSite<'static> {
        static CFG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
        ContactSite::new(
            CFG.get_or_init(Config::default),
            operation,
            "/nonexistent/tapectl-contact-test-nst",
            Medium::NoBackend,
        )
    }

    /// `(operation, outcome)` of the one contact row, asserted BY VALUE.
    fn only_contact(conn: &Connection) -> (String, Option<String>) {
        conn.query_row(
            "SELECT operation, outcome FROM cartridge_contacts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn direct_hash(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        format!("{:x}", h.finalize())
    }

    /// Encrypt `plaintext` to every key in `pubkeys` and return the raw
    /// ciphertext — a small buffered test-only helper (production code
    /// never buffers a whole ciphertext; see `read_slice`).
    fn encrypt_to(plaintext: &[u8], pubkeys: &[String]) -> Vec<u8> {
        crate::staging::encrypt_data(plaintext, pubkeys).unwrap()
    }

    /// Build a one-slice `MemStore` (position 0) plus the matching
    /// `WritePositionInfo` fixture for `plaintext` encrypted to `pubkeys`.
    /// `block_size` drives `MemStore`'s on-tape zero-padding, so even a
    /// small fixture exercises the true/padding trim, not just the
    /// no-padding-needed case.
    fn build_fixture(
        plaintext: &[u8],
        pubkeys: &[String],
        block_size: usize,
    ) -> (MemStore, WritePositionInfo) {
        let ciphertext = encrypt_to(plaintext, pubkeys);
        let sha256_encrypted = direct_hash(&ciphertext);
        let sha256_plain = direct_hash(plaintext);
        let encrypted_bytes = ciphertext.len() as i64;

        let mut store = MemStore::new(block_size);
        store
            .execute(&mut Cursor::new(ciphertext), encrypted_bytes as u64, false)
            .unwrap();

        let wp = WritePositionInfo {
            stage_set_id: 1,
            volume_id: 1,
            slice_number: 1,
            position: "0".to_string(),
            sha256_plain,
            sha256_encrypted,
            encrypted_bytes,
            size_bytes: plaintext.len() as i64,
        };

        (store, wp)
    }

    /// One slice read through a [`Supply`] over a single store: the cartridge
    /// in the drive is the only one there is, so nothing can be substituted
    /// (and this is the path every restore took before issue #480).
    fn read_slice(
        store: &mut dyn Store,
        wp: &WritePositionInfo,
        identities: &[AnyIdentity],
    ) -> Result<Vec<u8>> {
        let conn = crate::db::open_memory().unwrap();
        let site = site(Operation::RestoreUnit);
        let open = site.open_contact(&conn, None);
        let mut bay = FixedBay(store);
        let mut supply = Supply::start(&conn, &mut bay, open, None, "TEST", site);
        let r = supply.read_slice(wp, identities, None).and_then(|read| {
            // A slice nothing could read is a bad slice, not an error of the
            // restore (item 264, #583): a test of the read itself sees it so.
            if let Some(why) = read.bad {
                return Err(TapectlError::Other(why));
            }
            assert!(read.holes.is_empty(), "a clean read has no hole");
            assert!(read.unavailable.is_none());
            assert_eq!(read.authentic_bytes, read.bytes.len() as u64);
            Ok(read.bytes)
        });
        supply.finish(r.as_ref().err());
        r
    }

    // --- RestoreScratch (issue #102) -------------------------------------

    /// The guard's whole point: the directory goes away when the scope does,
    /// with no explicit cleanup call anywhere.
    #[test]
    fn scratch_dir_is_removed_when_the_guard_drops() {
        let tmp = TempDir::new().unwrap();
        let scratch = tmp.path().join(".tapectl-restore-tmp");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("restore.scratch"), b"decrypted archive bytes").unwrap();

        {
            let _guard = RestoreScratch(scratch.clone());
            assert!(scratch.exists());
        }

        assert!(
            !scratch.exists(),
            "the scratch directory outlived its guard, so decrypted slices \
             would be left in the operator's destination"
        );
    }

    /// The case that motivated the issue: an error propagating out of the
    /// scope with `?` must still clean up. A guard that only cleaned on the
    /// happy path would pass the test above and fail this one.
    #[test]
    fn scratch_dir_is_removed_when_the_scope_exits_via_an_error() {
        let tmp = TempDir::new().unwrap();
        let scratch = tmp.path().join(".tapectl-restore-tmp");

        fn fails_after_creating(scratch: &Path) -> Result<()> {
            fs::create_dir_all(scratch)?;
            let _guard = RestoreScratch(scratch.to_path_buf());
            fs::write(scratch.join("restore.scratch"), b"decrypted archive bytes")?;
            Err(TapectlError::Other("checksum mismatch".into()))
        }

        assert!(fails_after_creating(&scratch).is_err());
        assert!(
            !scratch.exists(),
            "a failure mid-restore left decrypted slices behind"
        );
    }

    /// Removal failure must not panic and must not mask the original error —
    /// `Drop` cannot report one, so it warns and moves on. Simulated by
    /// pointing the guard at a path that no longer exists, which is also the
    /// real double-cleanup case (`restore_file`'s outer `TempDir` can remove
    /// the tree first).
    #[test]
    fn a_missing_scratch_dir_is_not_an_error_on_drop() {
        let tmp = TempDir::new().unwrap();
        drop(RestoreScratch(tmp.path().join("never-created")));
    }

    /// **Wiring test.** The three above prove the guard; this proves
    /// `restore_unit` actually uses it. Without it, all three still pass
    /// while the scratch directory leaks — the exact "test the wiring, not
    /// just the pure function" trap this repo has hit before.
    ///
    /// Drives a REAL failure through `restore_unit`: the fixture has a unit,
    /// a volume and a write position (so the function gets past its early
    /// returns and creates the scratch dir), but the keys directory is empty,
    /// so identity loading fails immediately afterwards. No tape needed.
    #[test]
    fn restore_unit_leaves_no_scratch_dir_when_it_fails_partway() {
        let home = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        let paths = TapectlPaths::new(home.path().join(".tapectl"));
        paths.ensure_dirs().unwrap();

        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('alice', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'photos', ?1, 'mtime_size', 1, 'active')",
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
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size)
             VALUES (?1, 'staged', 104857600)",
            [snap_id],
        )
        .unwrap();
        let ss_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_slices (stage_set_id, slice_number, size_bytes,
                                       encrypted_bytes, sha256_plain, sha256_encrypted)
             VALUES (?1, 1, 1000, 1100, 'abc123', 'def456')",
            [ss_id],
        )
        .unwrap();
        let slice_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
             VALUES ('L6-0001', 'lto', 'primary', 'LTO-6', 2500000000000, 'sealed')",
            [],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![ss_id, snap_id, vol_id],
        )
        .unwrap();
        let write_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
             VALUES (?1, ?2, '8', 'written')",
            params![write_id, slice_id],
        )
        .unwrap();

        let dest_str = dest.path().to_string_lossy().to_string();
        let result = restore(
            &conn,
            &paths,
            &Config::default(),
            &RestoreRequest {
                from: Some("L6-0001"),
                ..RestoreRequest::unit("photos", &dest_str)
            },
            RestoreDrive::device("/dev/null", 524288),
        );

        assert!(
            result.is_err(),
            "fixture is supposed to fail (no keys) — if this ever succeeds the \
             test is no longer exercising the failure path"
        );
        let scratch = dest.path().join(".tapectl-restore-tmp");
        assert!(
            !scratch.exists(),
            "restore_unit failed and left {} behind — that directory holds \
             DECRYPTED archive slices in the operator's destination",
            scratch.display()
        );
    }

    // --- read_slice (the 4 required scenarios) --------------------

    #[test]
    fn round_trip_reproduces_the_exact_original_plaintext() {
        let kp = crate::crypto::keys::generate_keypair();
        let pubkeys = vec![kp.public_key.clone()];
        let identity: AnyIdentity = kp.secret_key.parse().unwrap();

        let plaintext = b"restore round-trip content, repeated a bit. ".repeat(50);
        let (mut store, wp) = build_fixture(&plaintext, &pubkeys, 4096);

        let restored = read_slice(&mut store, &wp, &[identity]).unwrap();

        assert_eq!(restored.len(), plaintext.len());
        assert_eq!(restored, plaintext);
    }

    #[test]
    fn corruption_is_detected_and_names_the_slice() {
        let kp = crate::crypto::keys::generate_keypair();
        let pubkeys = vec![kp.public_key.clone()];
        let identity: AnyIdentity = kp.secret_key.parse().unwrap();

        let plaintext = b"content that will be corrupted on tape".to_vec();
        let (mut store, wp) = build_fixture(&plaintext, &pubkeys, 4096);

        // Flip a byte well within the true (unpadded) ciphertext region —
        // same style as `store::tests::confirm_detects_content_hash_mismatch_
        // only_at_integrity_tier`'s `store.files[4][100] ^= 0xFF`.
        store.files[0][5] ^= 0xFF;

        let err = read_slice(&mut store, &wp, &[identity]).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("checksum mismatch"), "got: {msg}");
        assert!(
            msg.contains(&wp.slice_number.to_string()),
            "error must name the slice, got: {msg}"
        );
    }

    #[test]
    fn trial_decryption_succeeds_when_the_correct_identity_is_not_first() {
        let wrong_kp = crate::crypto::keys::generate_keypair();
        let right_kp = crate::crypto::keys::generate_keypair();
        let wrong_identity: AnyIdentity = wrong_kp.secret_key.parse().unwrap();
        let right_identity: AnyIdentity = right_kp.secret_key.parse().unwrap();

        // Encrypted only to the "right" key — "wrong" cannot decrypt it.
        let pubkeys = vec![right_kp.public_key.clone()];
        let plaintext = b"only the right key can open this".to_vec();
        let (mut store, wp) = build_fixture(&plaintext, &pubkeys, 4096);

        // The right identity is SECOND in the list, proving the single
        // `decrypt()` call tries every identity (age's `obtain_payload_key`
        // does `find_map` over the header internally) rather than only ever
        // succeeding when the match happens to come first.
        let identities = vec![wrong_identity, right_identity];
        let restored = read_slice(&mut store, &wp, &identities).unwrap();

        assert_eq!(restored, plaintext);
    }

    #[test]
    fn multi_chunk_slice_restores_correctly() {
        let kp = crate::crypto::keys::generate_keypair();
        let pubkeys = vec![kp.public_key.clone()];
        let identity: AnyIdentity = kp.secret_key.parse().unwrap();

        // Several times RESTORE_STREAM_BUFFER (128 KiB) and age's own 64 KiB
        // STREAM chunk, with a small block_size so the ciphertext also
        // spans many MemStore-recorded on-tape blocks — exercises real
        // multi-chunk streaming on both the tape-read/trim side and the
        // decrypt/copy side, without staging anything close to a real
        // multi-GB slice in a unit test.
        let mut plaintext = Vec::new();
        for i in 0..20_000u32 {
            plaintext
                .extend_from_slice(format!("line {i} of multi-chunk restore content\n").as_bytes());
        }
        assert!(
            plaintext.len() > 512 * 1024,
            "fixture must exceed several buffers to be meaningful, got {} bytes",
            plaintext.len()
        );

        let (mut store, wp) = build_fixture(&plaintext, &pubkeys, 4096);

        let restored = read_slice(&mut store, &wp, &[identity]).unwrap();
        assert_eq!(restored, plaintext);
    }

    #[test]
    fn the_decrypt_buffer_is_one_age_chunk_independent_of_input_length() {
        // Structural guarantee behind the constant-memory claim: the decrypt
        // path holds one age chunk (64 KiB plus its tag) and the chunk it
        // returns, never the slice. Pinning the value means any future drift
        // toward whole-slice buffering is a deliberate, visible edit.
        assert_eq!(crate::crypto::chunks::CHUNK, 64 * 1024);
        assert_eq!(crate::crypto::chunks::ENCRYPTED_CHUNK, 64 * 1024 + 16);
    }

    /// A symlink in a unit must come back as a symlink from `restore file`,
    /// the way it already does from `restore unit`. `fs::copy` follows the
    /// link and writes the target's bytes, so the two commands disagreed
    /// about the same archive entry.
    #[test]
    fn a_symlink_is_restored_as_a_symlink_not_as_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, b"payload").unwrap();
        let link = dir.path().join("link-ok");
        std::os::unix::fs::symlink("real.txt", &link).unwrap();

        let dest = dir.path().join("out").join("link-ok");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let meta = std::fs::symlink_metadata(&link).unwrap();
        place_restored_entry(&link, &meta, &dest).unwrap();

        assert!(
            std::fs::symlink_metadata(&dest).unwrap().is_symlink(),
            "restored entry must still be a symlink"
        );
        assert_eq!(std::fs::read_link(&dest).unwrap(), Path::new("real.txt"));
    }

    /// A symlink pointing outside the unit is legitimate and restores as a
    /// dangling link. The old `exists()` check followed it and reported the
    /// entry missing, which is the same dereferencing bug wearing a different
    /// hat: tar had restored it correctly and the command denied it was there.
    #[test]
    fn a_dangling_symlink_is_preserved_rather_than_called_missing() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("points-away");
        std::os::unix::fs::symlink("/nowhere/at/all", &link).unwrap();

        assert!(
            !link.exists(),
            "precondition: exists() denies a dangling link"
        );
        let meta = std::fs::symlink_metadata(&link).expect("symlink_metadata still sees it");

        let dest = dir.path().join("out").join("points-away");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        place_restored_entry(&link, &meta, &dest).unwrap();

        assert_eq!(
            std::fs::read_link(&dest).unwrap(),
            Path::new("/nowhere/at/all")
        );
    }

    /// A plain file still overwrites, and a symlink now overwrites too. Before
    /// the split these differed: `symlink()` refuses an existing path while
    /// `fs::copy` replaces one.
    #[test]
    fn both_arms_overwrite_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("f.txt");
        std::fs::write(&src, b"new").unwrap();
        let dest = dir.path().join("dest");
        std::fs::write(&dest, b"old").unwrap();

        let meta = std::fs::symlink_metadata(&src).unwrap();
        place_restored_entry(&src, &meta, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");

        let link = dir.path().join("l");
        std::os::unix::fs::symlink("f.txt", &link).unwrap();
        let lmeta = std::fs::symlink_metadata(&link).unwrap();
        place_restored_entry(&link, &lmeta, &dest).unwrap();
        assert!(std::fs::symlink_metadata(&dest).unwrap().is_symlink());
    }

    /// Review 15 #45 (X1-1): `restore file`'s scratch directory is made
    /// 0700 and new; one planted at its name after the preflight (a symlink
    /// to another account's directory, say) is refused with the preflight's
    /// own words, and what it points at is left alone.
    #[test]
    fn the_scratch_directory_is_made_private_and_never_taken_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("big").join(SCRATCH_NAME);
        let guard = make_scratch(&scratch).unwrap();
        let mode = std::fs::metadata(&scratch).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        drop(guard);
        assert!(!scratch.exists(), "the guard removes it");

        let theirs = dir.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::os::unix::fs::symlink(&theirs, &scratch).unwrap();
        let err = make_scratch(&scratch).err().expect("refused").to_string();
        assert!(err.contains("the scratch directory"), "{err}");
        assert!(err.contains("already exists"), "{err}");
        assert!(std::fs::symlink_metadata(&scratch).unwrap().is_symlink());
        assert!(theirs.is_dir());
    }

    /// Review 15 #45 (B4a-4): the copy across filesystems writes a new file
    /// at the destination name, never through a symlink there (`fs::copy`
    /// opens `dest` and follows it), as tar's `--overwrite` replaces the
    /// link; and an entry that is not a regular file is refused before it is
    /// opened (a FIFO's open would wait for a writer for ever).
    #[test]
    fn a_copy_replaces_a_symlink_at_the_destination_and_refuses_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("notes.txt");
        std::fs::write(&src, b"archived").unwrap();
        let victim = dir.path().join("bashrc");
        std::fs::write(&victim, b"the operator's own").unwrap();
        let dest = dir.path().join("dest");
        std::os::unix::fs::symlink(&victim, &dest).unwrap();

        let meta = std::fs::symlink_metadata(&src).unwrap();
        place_restored_entry(&src, &meta, &dest).unwrap();
        assert!(!std::fs::symlink_metadata(&dest).unwrap().is_symlink());
        assert_eq!(std::fs::read(&dest).unwrap(), b"archived");
        assert_eq!(std::fs::read(&victim).unwrap(), b"the operator's own");

        let fifo = dir.path().join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let meta = std::fs::symlink_metadata(&fifo).unwrap();
        let err = place_restored_entry(&fifo, &meta, &dir.path().join("pipe-out"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(!dir.path().join("pipe-out").exists());
    }

    /// Review 16 RR-4: a file `restore file --scratch` could not rename into
    /// place (the scratch directory is on another filesystem) is copied, and
    /// the copy keeps the modification time and the mode tar gave the scratch
    /// file (and its owner, where the process may set one); a symbolic link
    /// keeps its own time. What a copy cannot carry is said in one line.
    #[test]
    fn a_copy_keeps_the_restored_files_time_and_mode_and_says_what_it_cannot_carry() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_173_106);
        let src = dir.path().join("notes.txt");
        std::fs::write(&src, b"archived").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let meta = std::fs::symlink_metadata(&src).unwrap();
        let dest = dir.path().join("placed.txt");
        place_restored_entry(&src, &meta, &dest).unwrap();
        let placed = std::fs::symlink_metadata(&dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"archived");
        assert_eq!(placed.mtime(), 981_173_106, "the restored file's time");
        assert_eq!(placed.permissions().mode() & 0o7777, 0o640);
        assert_eq!((placed.uid(), placed.gid()), (meta.uid(), meta.gid()));

        // A symbolic link: its own time, never its target's.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        let old = nix::sys::time::TimeSpec::new(981_173_106, 0);
        nix::sys::stat::utimensat(
            None,
            &link,
            &old,
            &old,
            nix::sys::stat::UtimensatFlags::NoFollowSymlink,
        )
        .unwrap();
        let lmeta = std::fs::symlink_metadata(&link).unwrap();
        let ldest = dir.path().join("link-placed");
        place_restored_entry(&link, &lmeta, &ldest).unwrap();
        let placed = std::fs::symlink_metadata(&ldest).unwrap();
        assert!(placed.is_symlink());
        assert_eq!(placed.mtime(), 981_173_106, "the link's own time");

        // The one line: what the copy cannot carry, and, when the scratch
        // directory being on another filesystem is why, the way to keep it.
        let exdev = std::io::Error::from_raw_os_error(nix::libc::EXDEV);
        let across = copied_into_place(Some(&exdev));
        assert!(across.contains("another filesystem"), "{across}");
        assert!(across.contains("extended attributes"), "{across}");
        assert!(across.contains("ACL"), "{across}");
        assert!(across.contains("without --scratch"), "{across}");
        assert!(across.contains("again with --overwrite"), "{across}");
        // Any other refusal of the rename is named as itself, never as
        // another filesystem.
        let busy = std::io::Error::from_raw_os_error(nix::libc::EBUSY);
        let other = copied_into_place(Some(&busy));
        assert!(!other.contains("another filesystem"), "{other}");
        assert!(!other.contains("--scratch"), "{other}");
        assert!(other.contains(&busy.to_string()), "{other}");
        assert!(other.contains("ACL"), "{other}");
        for line in [&across, &other] {
            assert!(!line.contains("  "), "a lost line continuation: {line:?}");
        }
    }

    /// Review 16 RR-4: a copy that is in place is never failed for what
    /// could not be set on it. Each thing is a line for the caller to say.
    /// (Here nothing is at the path at all, so the owner, the mode and the
    /// time all fail: every errno is a warning, none an error.)
    #[test]
    fn what_cannot_be_set_on_a_copy_is_said_and_never_fails_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("notes.txt");
        std::fs::write(&src, b"archived").unwrap();
        let meta = std::fs::symlink_metadata(&src).unwrap();
        let not_kept = keep_owner_and_time(&meta, &dir.path().join("not-there"));
        let about = |what: &str| not_kept.iter().filter(|l| l.contains(what)).count();
        assert_eq!(
            (about("owner"), about("mode"), about("modification time")),
            (1, 1, 1),
            "{not_kept:?}"
        );
        // And nothing is said of a copy that took all three.
        let dest = dir.path().join("placed.txt");
        assert_eq!(
            place_restored_entry(&src, &meta, &dest).unwrap(),
            Vec::<String>::new()
        );
    }

    /// Issue #315: one volume can carry the SAME unit in several snapshot
    /// versions — every staged stage set rides the same write. Restore must
    /// select exactly ONE version's slices, the newest by default (the rule
    /// RESTORE.sh's `AWK_SELECT_VERSION` applies), never the union.
    mod version_selection {
        use super::*;

        pub(super) struct TwoVersions {
            pub conn: Connection,
            /// `stage_sets.id` of v1 (three slices) and v2 (one slice).
            pub v1_set: i64,
            pub v2_set: i64,
        }

        /// The seed-8 shape in miniature: `big` v1 with THREE slices and v2
        /// with ONE, both completed writes on `VOL-PM4`, positions 8..10 and
        /// 11. Different slice counts on purpose — a mix of the two is then
        /// visible in the count as well as in the stage-set ids.
        pub(super) fn two_versions_on_one_volume() -> TwoVersions {
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active')",
                [],
            )
            .unwrap();
            let tenant_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES ('big', 'big', ?1, 'mtime_size', 1, 'active')",
                params![tenant_id],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('VOL-PM4', 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
                [],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();

            let mut next_position = 8;
            let mut add_version = |version: i64, slices: i64| -> i64 {
                conn.execute(
                    "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                     VALUES (?1, ?2, 'staged', '/tmp', 1, 16)",
                    params![unit_id, version],
                )
                .unwrap();
                let snap_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                    params![snap_id],
                )
                .unwrap();
                let ss_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![ss_id, snap_id, volume_id],
                )
                .unwrap();
                let write_id = conn.last_insert_rowid();
                for n in 1..=slices {
                    conn.execute(
                        "INSERT INTO stage_slices
                            (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
                         VALUES (?1, ?2, 16, 16, 'aa', 'bb')",
                        params![ss_id, n],
                    )
                    .unwrap();
                    let slice_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO write_positions (write_id, stage_slice_id, position, status, sha256_on_volume)
                         VALUES (?1, ?2, ?3, 'written', 'bb')",
                        params![write_id, slice_id, next_position.to_string()],
                    )
                    .unwrap();
                    next_position += 1;
                }
                ss_id
            };
            let v1_set = add_version(1, 3);
            let v2_set = add_version(2, 1);
            TwoVersions {
                conn,
                v1_set,
                v2_set,
            }
        }

        /// The defect itself: with no version named, the positions returned
        /// are exactly v2's one slice — not v1's three plus v2's one, which
        /// a slice-number-keyed scratch name collapsed into v2's slice 1
        /// followed by v1's slices 2..3.
        #[test]
        fn the_default_selects_only_the_newest_versions_slices() {
            let f = two_versions_on_one_volume();
            // Positive control: the fixture really does carry both versions'
            // positions on the one volume — four written positions in all.
            let all: i64 = f
                .conn
                .query_row("SELECT COUNT(*) FROM write_positions", [], |r| r.get(0))
                .unwrap();
            assert_eq!(all, 4);
            assert_ne!(f.v1_set, f.v2_set);

            let sel = select_write_positions(&f.conn, "big", "VOL-PM4", None).unwrap();
            assert_eq!(sel.version, 2);
            assert_eq!(sel.stage_set_id, f.v2_set);
            assert_eq!(sel.versions_on_volume, vec![1, 2]);
            let sets: Vec<i64> = sel.positions.iter().map(|p| p.stage_set_id).collect();
            assert_eq!(sets, vec![f.v2_set], "only v2's one slice may be read");
            assert_eq!(sel.positions[0].position, "11");
        }

        /// `--version 1` selects exactly v1's three slices, in slice order,
        /// at v1's positions — and none of v2's.
        #[test]
        fn an_explicit_version_selects_exactly_that_versions_slices() {
            let f = two_versions_on_one_volume();
            let sel = select_write_positions(&f.conn, "big", "VOL-PM4", Some(1)).unwrap();
            assert_eq!(sel.version, 1);
            assert_eq!(sel.stage_set_id, f.v1_set);
            let rows: Vec<(i64, i64, &str)> = sel
                .positions
                .iter()
                .map(|p| (p.stage_set_id, p.slice_number, p.position.as_str()))
                .collect();
            assert_eq!(
                rows,
                vec![(f.v1_set, 1, "8"), (f.v1_set, 2, "9"), (f.v1_set, 3, "10")]
            );
        }

        /// A version the volume does not carry is refused, and the refusal
        /// names the versions it DOES carry.
        #[test]
        fn a_version_not_on_the_volume_is_refused_naming_the_ones_that_are() {
            let f = two_versions_on_one_volume();
            let err = select_write_positions(&f.conn, "big", "VOL-PM4", Some(9))
                .unwrap_err()
                .to_string();
            assert!(err.contains("no version 9"), "{err}");
            assert!(err.contains("VOL-PM4"), "{err}");
            assert!(err.contains("1, 2"), "{err}");
        }

        /// A unit with nothing on a volume the catalog knows keeps its old
        /// message.
        #[test]
        fn a_unit_with_nothing_on_the_volume_says_so() {
            let f = two_versions_on_one_volume();
            f.conn
                .execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES ('ELSEWHERE', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
            let err = select_write_positions(&f.conn, "big", "ELSEWHERE", None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("no data for unit \"big\""), "{err}");
        }

        /// Review 15 #39 (X4-2, X4-5): a label the catalog does not know is
        /// `VolumeNotFound` (with its did-you-mean), in `restore unit/file
        /// --from` and in `restore volume`; an erased volume is refused
        /// before the drive, dry run included, because its bytes are gone.
        #[test]
        fn an_unknown_or_erased_volume_is_refused_before_the_tape() {
            let f = two_versions_on_one_volume();
            let err = select_write_positions(&f.conn, "big", "VOL-PM9", None).unwrap_err();
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err:?}");
            let err = units_on_volume(&f.conn, "VOL-PM9").unwrap_err();
            assert!(matches!(err, TapectlError::VolumeNotFound(_)), "{err:?}");

            // Positive control: the volume reads before it is erased.
            select_write_positions(&f.conn, "big", "VOL-PM4", None).unwrap();
            units_on_volume(&f.conn, "VOL-PM4").unwrap();
            f.conn
                .execute(
                    "UPDATE volumes SET status = 'erased' WHERE label = 'VOL-PM4'",
                    [],
                )
                .unwrap();
            for err in [
                select_write_positions(&f.conn, "big", "VOL-PM4", None)
                    .unwrap_err()
                    .to_string(),
                units_on_volume(&f.conn, "VOL-PM4").unwrap_err().to_string(),
            ] {
                assert!(
                    err.contains("volume \"VOL-PM4\" was erased; its bytes are gone"),
                    "{err}"
                );
            }
        }

        /// Two stage sets of ONE version on one volume (two tapes compacted
        /// onto it): ONE set is selected, the later one, never both; and a
        /// set held whole before a later one held in part.
        #[test]
        fn two_stage_sets_of_one_version_select_the_later_set_only() {
            let f = two_versions_on_one_volume();
            // Re-point v1's stage set at v2's snapshot: now both sets are v2.
            let v2_snap: i64 = f
                .conn
                .query_row(
                    "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                    params![f.v2_set],
                    |r| r.get(0),
                )
                .unwrap();
            f.conn
                .execute(
                    "UPDATE stage_sets SET snapshot_id = ?1 WHERE id = ?2",
                    params![v2_snap, f.v1_set],
                )
                .unwrap();
            let sel = select_write_positions(&f.conn, "big", "VOL-PM4", None).unwrap();
            assert_eq!(sel.version, 2);
            assert!(f.v2_set > f.v1_set);
            assert_eq!(sel.stage_set_id, f.v2_set);
            assert!(sel.positions.iter().all(|p| p.stage_set_id == f.v2_set));
            assert_eq!(sel.positions.len(), 1);

            f.conn
                .execute(
                    "UPDATE writes SET status = 'range' WHERE stage_set_id = ?1",
                    params![f.v2_set],
                )
                .unwrap();
            let sel = select_write_positions(&f.conn, "big", "VOL-PM4", None).unwrap();
            assert_eq!(sel.stage_set_id, f.v1_set, "the one held whole");
        }

        /// ADR-0012 item 220: a dry run with no `--from` previews from the
        /// catalog's only holder of the unit, and with several lists them,
        /// each with its versions; `--version` narrows the holders to those
        /// of that version.
        #[test]
        fn a_dry_run_with_no_volume_named_uses_the_only_holder() {
            let f = two_versions_on_one_volume();
            assert_eq!(sole_holder(&f.conn, "big", None).unwrap(), "VOL-PM4");
            assert_eq!(sole_holder(&f.conn, "big", Some(1)).unwrap(), "VOL-PM4");
            let err = sole_holder(&f.conn, "big", Some(3))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("no volume in service holds \"big\" v3"),
                "{err}"
            );
            let err = sole_holder(&f.conn, "nope", None).unwrap_err();
            assert!(matches!(err, TapectlError::UnitNotFound(_)), "{err}");

            // A second volume holding v1: two holders without --version,
            // still one for v2.
            f.conn
                .execute(
                    "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                          capacity_bytes, status)
                     VALUES ('VOL-PM5', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                    [],
                )
                .unwrap();
            let other = f.conn.last_insert_rowid();
            let snap: i64 = f
                .conn
                .query_row(
                    "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
                    params![f.v1_set],
                    |r| r.get(0),
                )
                .unwrap();
            f.conn
                .execute(
                    "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                     VALUES (?1, ?2, ?3, 'completed')",
                    params![f.v1_set, snap, other],
                )
                .unwrap();
            let write = f.conn.last_insert_rowid();
            f.conn
                .execute(
                    "INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                     SELECT ?1, id, 7 + slice_number, 'written' FROM stage_slices
                      WHERE stage_set_id = ?2",
                    params![write, f.v1_set],
                )
                .unwrap();
            let err = sole_holder(&f.conn, "big", None).unwrap_err().to_string();
            assert!(
                err.contains("2 volumes hold \"big\": VOL-PM4 (v1, v2), VOL-PM5 (v1)"),
                "{err}"
            );
            assert!(err.contains("--from"), "{err}");
            assert_eq!(sole_holder(&f.conn, "big", Some(2)).unwrap(), "VOL-PM4");

            // A retired holder is not one.
            f.conn
                .execute(
                    "UPDATE volumes SET status = 'retired' WHERE id = ?1",
                    params![other],
                )
                .unwrap();
            assert_eq!(sole_holder(&f.conn, "big", None).unwrap(), "VOL-PM4");
        }
    }

    /// Restore is a contact (ADR-0012, issue #193) and corroborates before it
    /// makes a scratch directory, loads a key or reads a slice. Proves only
    /// that the CALL happens — the rule's own branches are drilled in
    /// `volume::binding`.
    mod contact {
        use super::*;
        use crate::store::Store;
        use crate::volume::layout;

        /// Enough catalog for `restore_unit_from_store` to reach the contact
        /// check: one tenant, unit, snapshot, stage set, slice, volume,
        /// completed write and written position.
        fn seed(conn: &Connection, volume_label: &str, unit_name: &str) {
            conn.execute(
                "INSERT INTO tenants (name, is_operator, status) VALUES ('t1', 0, 'active')",
                [],
            )
            .unwrap();
            let tenant_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
                 VALUES (?1, ?1, ?2, 'mtime_size', 1, 'active')",
                params![unit_name, tenant_id],
            )
            .unwrap();
            let unit_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
                 VALUES (?1, 1, 'staged', '/tmp', 1, 16)",
                params![unit_id],
            )
            .unwrap();
            let snap_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
                params![snap_id],
            )
            .unwrap();
            let ss_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO stage_slices
                    (stage_set_id, slice_number, size_bytes, encrypted_bytes, sha256_plain, sha256_encrypted)
                 VALUES (?1, 1, 16, 16, 'aa', 'bb')",
                params![ss_id],
            )
            .unwrap();
            let slice_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
                params![volume_label],
            )
            .unwrap();
            let volume_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![ss_id, snap_id, volume_id],
            )
            .unwrap();
            let write_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO write_positions (write_id, stage_slice_id, position, status, sha256_on_volume)
                 VALUES (?1, ?2, '4', 'written', 'bb')",
                params![write_id, slice_id],
            )
            .unwrap();
        }

        /// A MemStore whose File 0 is a real v2 ID thunk naming `label`.
        /// Nothing beyond File 0 is needed: the contact refusal must fire
        /// before anything else is read.
        fn tape_labelled(label: &str) -> MemStore {
            let thunk = layout::generate_file0(&layout::File0Params {
                label,
                uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                media_type: "LTO-6",
                tapectl_version: "0.0.0-test",
                nominal_capacity: 2_500_000_000_000,
                mam_capacity: 2_400_000_000_000,
                total_files: 6,
                mam_manufacturer: "TESTCO",
                mam_serial: "",
                mam_length: 846,
                mam_loads: 1,
                created_at: "2026-09-16T00:00:00Z",
                cartridge_identity_source: None,
            })
            .into_bytes();
            let mut store = MemStore::new(4096);
            store
                .execute(&mut Cursor::new(thunk.clone()), thunk.len() as u64, false)
                .unwrap();
            store
        }

        #[test]
        fn restore_refuses_a_tape_whose_file0_names_another_volume() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "RESTORE-WANT", "r-unit");
            let mut store = tape_labelled("RESTORE-LOADED");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());

            let err = restore_unit_from_store(
                &conn,
                &paths,
                &Config::default(),
                "r-unit",
                "RESTORE-WANT",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("wrong tape"), "{err}");
            assert!(err.contains("RESTORE-WANT"), "{err}");
            assert!(err.contains("RESTORE-LOADED"), "{err}");
            assert!(
                !dest.path().join(".tapectl-restore-tmp").exists(),
                "a refused contact must not have made a scratch directory"
            );
        }

        /// The DR shape: the same restore with the RIGHT tape gets past the
        /// contact check and fails later, on the key load — proving the
        /// refusal above is the contact check and not an unrelated early
        /// error.
        #[test]
        fn restore_with_the_right_tape_gets_past_the_contact_check() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "RESTORE-OK", "r-unit");
            let mut store = tape_labelled("RESTORE-OK");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());

            let err = restore_unit_from_store(
                &conn,
                &paths,
                &Config::default(),
                "r-unit",
                "RESTORE-OK",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            assert!(
                !err.contains("wrong tape"),
                "the contact check must have passed; got: {err}"
            );
        }

        // ── issue #435: restore names no volume; the loaded tape does ──

        /// The uuid `tape_labelled` writes into File 0.
        const TAPE_UUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        /// The contacts of the catalog, oldest first:
        /// `(operation, volume_id, outcome, detail)`.
        #[allow(clippy::type_complexity)]
        fn contact_rows(
            conn: &Connection,
        ) -> Vec<(String, Option<i64>, Option<String>, Option<String>)> {
            conn.prepare(
                "SELECT operation, volume_id, outcome, detail FROM cartridge_contacts ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        }

        /// The `detail` of the only contact.
        fn contact_detail(conn: &Connection) -> Option<String> {
            conn.query_row("SELECT detail FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap()
        }

        /// [`seed`], the volume carrying the uuid the loaded tape's File 0
        /// has. Returns the volume's id.
        fn seed_loaded(conn: &Connection, label: &str, unit_name: &str) -> i64 {
            seed(conn, label, unit_name);
            conn.execute(
                "UPDATE volumes SET uuid = ?1 WHERE label = ?2",
                params![TAPE_UUID, label],
            )
            .unwrap();
            conn.query_row(
                "SELECT id FROM volumes WHERE label = ?1",
                params![label],
                |r| r.get(0),
            )
            .unwrap()
        }

        /// A `TapeStore` over a `FakeTape` holding `tape`'s files, so every
        /// head motion is recorded.
        fn on_fake_tape(tape: &MemStore) -> (crate::tape::fake::FakeTape, TapeStore) {
            let fake = crate::tape::fake::FakeTape::with_files(tape.files.clone(), 4096);
            let store = TapeStore::from_ops(fake.boxed(), 0).unwrap();
            (fake, store)
        }

        /// No `--from`: the volume File 0 names is the one restored from —
        /// the restore gets past its contact check on it (and fails later,
        /// on the key load these fixtures do not have), records its contact
        /// against that volume, and moves the head exactly as the same
        /// restore with the label typed does: File 0 is read once.
        #[test]
        fn restore_with_no_from_restores_from_the_volume_file0_names() {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_loaded(&conn, "RL-ONE", "rl-unit");
            let tape = tape_labelled("RL-ONE");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());
            let dest_dir = dest.path().to_string_lossy().into_owned();
            let (fake, mut store) = on_fake_tape(&tape);

            let err = restore_unit_from_loaded_store(
                &conn,
                &paths,
                &Config::default(),
                "rl-unit",
                RestoreTarget::Unit {
                    dest_dir: &dest_dir,
                },
                &RestoreOptions::default(),
                None,
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            for refusal in [
                "wrong tape",
                "does not identify",
                "no volume with that uuid",
            ] {
                assert!(
                    !err.contains(refusal),
                    "the loaded volume was found and its contact check passed: {err}"
                );
            }
            assert_eq!(
                contact_rows(&conn),
                vec![(
                    "restore unit".to_string(),
                    Some(volume_id),
                    // The fixture has no key, so the restore fails past the
                    // contact check; what matters here is that it got there
                    // on ONE contact (issue #442), not a second one opened
                    // after the first.
                    Some("failed".to_string()),
                    contact_detail(&conn)
                )],
                "one contact, naming the volume"
            );
            assert!(
                !contact_detail(&conn)
                    .unwrap_or_default()
                    .contains("no volume with that uuid"),
                "the contact failed on the key load, not on finding the volume"
            );

            // The same restore with the label typed, on a fresh copy of the
            // same tape: identical head motion.
            let conn2 = crate::db::open_memory().unwrap();
            seed_loaded(&conn2, "RL-ONE", "rl-unit");
            let (fake2, mut store2) = on_fake_tape(&tape);
            let _ = restore_unit_from_store(
                &conn2,
                &paths,
                &Config::default(),
                "rl-unit",
                "RL-ONE",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest_dir,
                },
                &RestoreOptions::default(),
                &mut store2,
                site(Operation::RestoreUnit),
            );
            assert_eq!(
                fake.ops(),
                fake2.ops(),
                "no `--from` costs the same head motion as naming the volume"
            );
            assert!(
                fake.ops().contains(&crate::tape::fake::Op::ReadHead(0)),
                "positive control: File 0 was read"
            );
        }

        /// A tape this catalog does not know is refused, naming what File 0
        /// says, before the catalog's refusals, any scratch directory, any
        /// key. The drive was opened and File 0 read, so it is ONE contact,
        /// `failed`, with the reason and no volume (issue #442).
        #[test]
        fn restore_with_no_from_refuses_a_tape_the_catalog_does_not_know() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "RL-KNOWN", "rl-unit");
            conn.execute("UPDATE volumes SET uuid = 'some-other-uuid'", [])
                .unwrap();
            let mut store = tape_labelled("RL-LOADED");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());
            let dest_dir = dest.path().to_string_lossy().into_owned();

            let err = restore_unit_from_loaded_store(
                &conn,
                &paths,
                &Config::default(),
                "rl-unit",
                RestoreTarget::Unit {
                    dest_dir: &dest_dir,
                },
                &RestoreOptions::default(),
                None,
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();

            assert!(
                err.contains("\"RL-LOADED\"") && err.contains(TAPE_UUID),
                "{err}"
            );
            assert!(err.contains("no volume with that uuid"), "{err}");
            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "one contact: {contacts:?}");
            let (operation, volume_id, outcome, detail) = &contacts[0];
            assert_eq!(operation, "restore unit");
            assert_eq!(*volume_id, None, "the catalog has no volume for this tape");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail
                    .as_deref()
                    .is_some_and(|d| d.contains("no volume with that uuid")),
                "the reason is recorded: {detail:?}"
            );
            let closed: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM cartridge_contacts WHERE closed_at IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(closed, 1, "closed, not left to read as a crash");
            let restores: i64 = conn
                .query_row("SELECT COUNT(*) FROM restores", [], |r| r.get(0))
                .unwrap();
            assert_eq!(restores, 0, "no restore began, so no restores row");
            assert!(!dest.path().join(".tapectl-restore-tmp").exists());
        }

        /// A refusal of the checks a named volume makes before the tape
        /// (`plan_before_tape`) comes AFTER File 0 here, with the drive
        /// open: one contact, `failed`, with the reason, naming the volume
        /// the catalog resolved (issue #442). Nothing is restored and no
        /// `restores` row is written, as for a named volume's refusal.
        #[test]
        fn restore_with_no_from_records_a_plan_refusal_as_a_failed_contact() {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_loaded(&conn, "RL-PLAN", "rl-unit");
            let tape = tape_labelled("RL-PLAN");
            let home = TempDir::new().unwrap();
            let paths = TapectlPaths::new(home.path().to_path_buf());
            // A destination that is not empty: refused before any slice is read.
            let dest = TempDir::new().unwrap();
            fs::write(dest.path().join("already-here"), b"x").unwrap();
            let dest_dir = dest.path().to_string_lossy().into_owned();
            let (fake, mut store) = on_fake_tape(&tape);

            let err = restore_unit_from_loaded_store(
                &conn,
                &paths,
                &Config::default(),
                "rl-unit",
                RestoreTarget::Unit {
                    dest_dir: &dest_dir,
                },
                &RestoreOptions::default(),
                None,
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("it is not empty"), "{err}");

            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "one contact: {contacts:?}");
            let (operation, contact_volume, outcome, detail) = &contacts[0];
            assert_eq!(operation, "restore unit");
            assert_eq!(*contact_volume, Some(volume_id), "the volume File 0 named");
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert!(
                detail
                    .as_deref()
                    .is_some_and(|d| d.contains("it is not empty")),
                "the reason is recorded: {detail:?}"
            );
            let restores: i64 = conn
                .query_row("SELECT COUNT(*) FROM restores", [], |r| r.get(0))
                .unwrap();
            assert_eq!(restores, 0, "the restore never began");
            assert!(
                fake.ops().contains(&crate::tape::fake::Op::ReadHead(0)),
                "positive control: the drive was in use (File 0 was read)"
            );
            assert!(
                !fake
                    .ops()
                    .iter()
                    .any(|o| matches!(o, crate::tape::fake::Op::Read(_))),
                "and no slice was read: {:?}",
                fake.ops()
            );
        }

        /// The same for a unit the catalog does not have on the volume.
        #[test]
        fn restore_with_no_from_records_an_unknown_unit_as_a_failed_contact() {
            let conn = crate::db::open_memory().unwrap();
            let volume_id = seed_loaded(&conn, "RL-NOUNIT", "rl-unit");
            let tape = tape_labelled("RL-NOUNIT");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());
            let dest_dir = dest.path().join("out").to_string_lossy().into_owned();
            let (_fake, mut store) = on_fake_tape(&tape);

            let err = restore_unit_from_loaded_store(
                &conn,
                &paths,
                &Config::default(),
                "no-such-unit",
                RestoreTarget::Unit {
                    dest_dir: &dest_dir,
                },
                &RestoreOptions::default(),
                None,
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("no-such-unit"), "{err}");

            let contacts = contact_rows(&conn);
            assert_eq!(contacts.len(), 1, "{contacts:?}");
            assert_eq!(contacts[0].1, Some(volume_id));
            assert_eq!(contacts[0].2.as_deref(), Some("failed"));
            assert!(
                contacts[0]
                    .3
                    .as_deref()
                    .is_some_and(|d| d.contains("no-such-unit")),
                "{contacts:?}"
            );
        }

        // ── issue #296: the contact ROW ──

        /// `restore unit` records its contact, refusal and all: a cartridge
        /// was in a drive and File 0 was read off it, which is what
        /// `cartridge_contacts` records. `operation` and `outcome` are
        /// asserted BY VALUE — a row exists either way, and "which command,
        /// ending how" is the whole question.
        #[test]
        fn a_restore_refused_for_the_wrong_tape_still_records_its_contact() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "RC-WANT", "rc-unit");
            let mut store = tape_labelled("RC-LOADED");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());

            restore_unit_from_store(
                &conn,
                &paths,
                &Config::default(),
                "rc-unit",
                "RC-WANT",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err();

            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1);
            let (operation, outcome) = only_contact(&conn);
            assert_eq!(operation, "restore unit");
            assert_eq!(outcome.as_deref(), Some("failed"));

            // The contact names the volume the operator asked for — the one
            // this command is about, not the one File 0 turned out to claim.
            let want: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'RC-WANT'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let vol: Option<i64> = conn
                .query_row("SELECT volume_id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(vol, Some(want));
        }

        /// The positive control for the assertion above: with the RIGHT tape
        /// the restore gets past the contact check and fails later, on the
        /// key load — and STILL records exactly one contact, proving the row
        /// above is not an artefact of the refusal path.
        #[test]
        fn a_restore_that_passes_the_contact_check_records_exactly_one_contact() {
            let conn = crate::db::open_memory().unwrap();
            seed(&conn, "RC-OK", "rc-unit");
            let mut store = tape_labelled("RC-OK");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());

            let err = restore_unit_from_store(
                &conn,
                &paths,
                &Config::default(),
                "rc-unit",
                "RC-OK",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                site(Operation::RestoreUnit),
            )
            .unwrap_err()
            .to_string();
            assert!(!err.contains("wrong tape"), "{err}");

            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1, "one command holding the drive is one contact");
            assert_eq!(only_contact(&conn).0, "restore unit");
        }

        /// `(outcome, cartridge_id, volume_id, backend_name, identity_reason)`.
        type RawRow = (
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
        );

        /// `restore raw-volume`'s contact row after `restore_raw_volume`
        /// over `store`: `(outcome, cartridge_id, volume_id, backend_name,
        /// identity_reason)`. The dump itself fails — `tape_labelled` writes
        /// File 0 only and `restore_raw` needs the front index at File 3 —
        /// which is beside the point: recording the contact must not depend
        /// on the dump succeeding.
        fn raw_volume_contact(conn: &Connection, config: &Config, medium: Medium<'_>) -> RawRow {
            let mut store = tape_labelled("RAW-VOL");
            let dest = TempDir::new().unwrap();
            let _ = restore_raw_volume(
                conn,
                &mut store,
                dest.path(),
                None,
                &crate::volume::raw::RawSelection::all(),
                ContactSite::new(config, Operation::RestoreRawVolume, "/dev/null", medium),
            );
            assert_eq!(only_contact(conn).0, "restore raw-volume");
            conn.query_row(
                "SELECT outcome, cartridge_id, volume_id, backend_name, identity_reason
                 FROM cartridge_contacts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
        }

        fn lto0() -> crate::config::LtoBackendConfig {
            crate::config::LtoBackendConfig {
                name: "lto0".to_string(),
                device_tape: "/dev/null".to_string(),
                device_sg: "/dev/sg-nonexistent".to_string(),
                generation: "LTO-6".to_string(),
                capacity_override: None,
                fill_ceiling: 0.95,
                enospc_buffer: "1GiB".to_string(),
                post_warning_bytes: None,
            }
        }

        /// Issue #316: where the CLI read the MAM, the contact says what the
        /// read found — not the since-removed "no MAM read is attempted"
        /// reason (issue #318), which denied a read the journal recorded. The serial is on no registered cartridge
        /// (a DR catalog that never saw this tape), so the reason is
        /// `REASON_SERIAL_UNREGISTERED`, and the backend the read went
        /// through is recorded.
        #[test]
        fn restore_raw_volume_contact_reflects_the_mam_read_the_cli_took() {
            let conn = crate::db::open_memory().unwrap();
            let backend = lto0();
            let mut config = Config::default();
            config.backends.lto.push(backend.clone());
            let mam = crate::tape::mam::MamInfo {
                serial: Some("RAWSERIAL01".to_string()),
                load_count: Some(12),
                ..Default::default()
            };

            let (outcome, cartridge, volume, backend_name, reason) = raw_volume_contact(
                &conn,
                &config,
                Medium::Observed {
                    backend: &backend,
                    mam: &mam,
                },
            );
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert_eq!(
                reason.as_deref(),
                Some(crate::tape::contact::REASON_SERIAL_UNREGISTERED)
            );
            assert_eq!(backend_name.as_deref(), Some("lto0"));
            assert_eq!(
                cartridge, None,
                "no registered cartridge carries that serial"
            );
            assert_eq!(
                volume, None,
                "raw-volume runs against whatever tape is loaded"
            );

            // And a registered serial names its cartridge: the read is used.
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO cartridges (barcode, media_type, serial_number, nominal_capacity)
                 VALUES ('RAW001L6', 'LTO-6', 'RAWSERIAL01', 2500000000000)",
                [],
            )
            .unwrap();
            let cid = conn.last_insert_rowid();
            let (_, cartridge, _, _, reason) = raw_volume_contact(
                &conn,
                &config,
                Medium::Observed {
                    backend: &backend,
                    mam: &mam,
                },
            );
            assert_eq!(cartridge, Some(cid));
            assert_eq!(reason, None);
        }

        // ── issue #314: every contact names its drive ──

        fn drive(serial: Option<&str>) -> crate::tape::drive_identity::DriveIdentity {
            crate::tape::drive_identity::DriveIdentity {
                serial: serial.map(str::to_string),
                vendor: Some("HP".to_string()),
                model: Some("Ultrium 6-SCSI".to_string()),
                firmware_rev: Some("35GD".to_string()),
            }
        }

        /// The serial of the drive the one contact row names, via the FK —
        /// `None` when `drive_id` is NULL. By VALUE: "some drive id" cannot
        /// pass for "this drive".
        fn contact_drive_serial(conn: &Connection) -> Option<String> {
            conn.query_row(
                "SELECT d.serial FROM cartridge_contacts c LEFT JOIN drives d ON d.id = c.drive_id",
                [],
                |r| r.get(0),
            )
            .unwrap()
        }

        fn drive_rows(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM drives", [], |r| r.get(0))
                .unwrap()
        }

        /// `restore unit` over a store, with the backend resolved and the
        /// drive answering `identity`. Returns the contact's drive serial.
        fn restore_unit_drive(
            conn: &Connection,
            identity: &crate::tape::drive_identity::DriveIdentity,
            observed: bool,
        ) -> Option<String> {
            seed(conn, "RD-VOL", "rd-unit");
            let mut store = tape_labelled("RD-VOL");
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());
            let backend = lto0();
            let mut config = Config::default();
            if observed {
                config.backends.lto.push(backend.clone());
            }
            let mam = crate::tape::mam::MamInfo::default();
            let medium = if observed {
                Medium::Observed {
                    backend: &backend,
                    mam: &mam,
                }
            } else {
                Medium::NoBackend
            };
            let _ = restore_unit_from_store(
                conn,
                &paths,
                &Config::default(),
                "rd-unit",
                "RD-VOL",
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                ContactSite::new(&config, Operation::RestoreUnit, "/dev/null", medium)
                    .with_drive_identity(identity),
            );
            assert_eq!(only_contact(conn).0, "restore unit");
            contact_drive_serial(conn)
        }

        /// Issue #314: `restore unit` collected no health then, so before the
        /// fix its contact never named a drive (4 of 4 NULL in the gate). The
        /// read path is exactly where a drive fault shows up — the contact
        /// is attributed at open, from the identity read alone (and, since
        /// #320, again by its post-command reading, to the same drive).
        #[test]
        fn a_restore_unit_contact_names_the_drive_it_was_made_with() {
            let conn = crate::db::open_memory().unwrap();
            let serial = restore_unit_drive(&conn, &drive(Some("HUJ808A5L4")), true);
            assert_eq!(serial.as_deref(), Some("HUJ808A5L4"));
        }

        /// No serial: the drive is unknown, and unknown is recorded by
        /// absence — NULL `drive_id`, and no `drives` row invented from the
        /// vendor/model it did give.
        #[test]
        fn a_restore_unit_contact_with_no_drive_serial_names_no_drive() {
            let conn = crate::db::open_memory().unwrap();
            assert_eq!(restore_unit_drive(&conn, &drive(None), true), None);
            assert_eq!(drive_rows(&conn), 0, "no serial, no drives row");
        }

        /// The DR machine: no backend configured, so nothing to ask — the
        /// identity is never consulted even when one is on offer, and the
        /// contact names no drive. The positive control is the test two
        /// above: the SAME identity with a backend is recorded.
        #[test]
        fn a_restore_unit_contact_with_no_backend_names_no_drive() {
            let conn = crate::db::open_memory().unwrap();
            assert_eq!(
                restore_unit_drive(&conn, &drive(Some("HUJ808A5L4")), false),
                None
            );
            assert_eq!(drive_rows(&conn), 0, "no backend, no identity read");
        }

        /// `restore raw-volume` — a second read path, the heir/DR one —
        /// names its drive the same way, through the same seam.
        #[test]
        fn a_restore_raw_volume_contact_names_the_drive_it_was_made_with() {
            let conn = crate::db::open_memory().unwrap();
            let backend = lto0();
            let mut config = Config::default();
            config.backends.lto.push(backend.clone());
            let mam = crate::tape::mam::MamInfo::default();
            let identity = drive(Some("XYZZY_A1"));
            let mut store = tape_labelled("RAW-DRIVE");
            let dest = TempDir::new().unwrap();
            let _ = restore_raw_volume(
                &conn,
                &mut store,
                dest.path(),
                None,
                &crate::volume::raw::RawSelection::all(),
                ContactSite::new(
                    &config,
                    Operation::RestoreRawVolume,
                    "/dev/null",
                    Medium::Observed {
                        backend: &backend,
                        mam: &mam,
                    },
                )
                .with_drive_identity(&identity),
            );
            assert_eq!(only_contact(&conn).0, "restore raw-volume");
            assert_eq!(contact_drive_serial(&conn).as_deref(), Some("XYZZY_A1"));
        }

        // ── issue #320: a read-path contact takes ONE post-command health
        //    reading — one sweep, one `health_logs` row, both naming it ──

        use crate::tape::log_pages::tests::{
            assert_each_page_read_once, assert_one_reading_for, FixtureSource, LISTED,
        };
        use std::cell::RefCell;

        /// The id of the one contact row.
        fn only_contact_id(conn: &Connection) -> i64 {
            conn.query_row("SELECT id FROM cartridge_contacts", [], |r| r.get(0))
                .unwrap()
        }

        fn journal_rows(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM log_page_journal", [], |r| r.get(0))
                .unwrap()
        }

        fn health_rows(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM health_logs", [], |r| r.get(0))
                .unwrap()
        }

        /// `restore unit` over a `MemStore` whose File 0 is `loaded`, the
        /// catalog asking for `want`, the drive `device` in `config`, the
        /// log pages answered by `src`. Returns the command's result as a
        /// string, `Ok` or the error.
        #[allow(clippy::too_many_arguments)]
        fn restore_unit_swept(
            conn: &Connection,
            config: &Config,
            device: &str,
            want: &str,
            loaded: &str,
            src: &RefCell<FixtureSource>,
        ) -> std::result::Result<RestoreReport, String> {
            seed(conn, want, "rh-unit");
            let mut store = tape_labelled(loaded);
            let dest = TempDir::new().unwrap();
            let paths = TapectlPaths::new(dest.path().to_path_buf());
            let identity = drive(Some("HUJ808A5L4"));
            let backend = lto0();
            let mam = crate::tape::mam::MamInfo::default();
            restore_unit_from_store(
                conn,
                &paths,
                &Config::default(),
                "rh-unit",
                want,
                1,
                RestoreTarget::Unit {
                    dest_dir: &dest.path().to_string_lossy(),
                },
                &RestoreOptions::default(),
                &mut store,
                ContactSite::new(
                    config,
                    Operation::RestoreUnit,
                    device,
                    Medium::Observed {
                        backend: &backend,
                        mam: &mam,
                    },
                )
                .with_drive_identity(&identity)
                .with_log_source(src),
            )
            .map_err(|e| e.to_string())
        }

        fn swept_config() -> Config {
            let mut config = Config::default();
            config.backends.lto.push(lto0());
            config
        }

        /// A `restore unit` whose contact check passes (it then fails on the
        /// key load, which is beside the point — the sweep is post-command,
        /// on every outcome) takes exactly one sweep and one `restore`
        /// reading, both naming its contact and its volume; the drive the
        /// reading identified is the contact's.
        #[test]
        fn a_restore_unit_contact_takes_exactly_one_health_reading() {
            let conn = crate::db::open_memory().unwrap();
            let src = RefCell::new(FixtureSource::default());
            let err =
                restore_unit_swept(&conn, &swept_config(), "/dev/null", "RH-OK", "RH-OK", &src)
                    .unwrap_err();
            assert!(!err.contains("wrong tape"), "past the contact check: {err}");

            let cid = only_contact_id(&conn);
            let vid: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'RH-OK'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                src.borrow().order,
                LISTED.to_vec(),
                "one sweep, every listed page"
            );
            assert_each_page_read_once(&src.borrow().reads);
            assert_one_reading_for(&conn, cid, "restore unit", Some(vid), LISTED.len());
            assert_eq!(contact_drive_serial(&conn).as_deref(), Some("HUJ808A5L4"));
        }

        /// A restore REFUSED at the contact check still took a contact, so
        /// it still takes its reading — a failed read path is the one whose
        /// counters matter most.
        #[test]
        fn a_restore_unit_refused_for_the_wrong_tape_still_takes_its_reading() {
            let conn = crate::db::open_memory().unwrap();
            let src = RefCell::new(FixtureSource::default());
            let err = restore_unit_swept(
                &conn,
                &swept_config(),
                "/dev/null",
                "RH-WANT",
                "RH-LOADED",
                &src,
            )
            .unwrap_err();
            assert!(err.contains("wrong tape"), "{err}");
            let cid = only_contact_id(&conn);
            let vid: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'RH-WANT'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_one_reading_for(&conn, cid, "restore unit", Some(vid), LISTED.len());
        }

        /// Issue #313 on the READ path, ungated: `--device` spelled by-id
        /// (a symlink) while the backend is configured by its node still
        /// finds the backend, so the reading happens. Pairs with the gate's
        /// `health_by_id_restore`.
        #[test]
        fn a_by_id_restore_unit_contact_still_takes_its_reading() {
            let tmp = TempDir::new().unwrap();
            // Not a node name sysfs knows (the sweep asks #329's pairing
            // check, review 15 #48): a host with a real nst1 would prove
            // this fixture mispaired.
            let nst = tmp.path().join("nst-fixture1");
            std::fs::File::create(&nst).unwrap();
            let by_id = tmp.path().join("scsi-XYZZY_A1-nst");
            std::os::unix::fs::symlink(&nst, &by_id).unwrap();
            let mut config = Config::default();
            let mut bk = lto0();
            bk.device_tape = nst.display().to_string();
            config.backends.lto.push(bk);

            let conn = crate::db::open_memory().unwrap();
            let src = RefCell::new(FixtureSource::default());
            let _ = restore_unit_swept(
                &conn,
                &config,
                &by_id.display().to_string(),
                "RH-BYID",
                "RH-BYID",
                &src,
            );
            let cid = only_contact_id(&conn);
            let vid: i64 = conn
                .query_row("SELECT id FROM volumes WHERE label = 'RH-BYID'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_one_reading_for(&conn, cid, "restore unit", Some(vid), LISTED.len());
        }

        /// The DR machine: no backend claims the device, so no sweep is
        /// taken — the source is never asked — and no health or journal row
        /// is written; and the restore ends EXACTLY as it does with the
        /// health reading taken (positive control: the same command with a
        /// backend does read).
        #[test]
        fn a_dr_restore_with_no_backend_takes_no_reading_and_ends_the_same() {
            let dr = crate::db::open_memory().unwrap();
            let dr_src = RefCell::new(FixtureSource::default());
            let dr_result = restore_unit_swept(
                &dr,
                &Config::default(),
                "/dev/null",
                "RH-DR",
                "RH-DR",
                &dr_src,
            );
            assert!(dr_src.borrow().reads.is_empty(), "no backend, no sweep");
            assert_eq!(health_rows(&dr), 0);
            assert_eq!(journal_rows(&dr), 0);
            assert_eq!(
                only_contact(&dr).0,
                "restore unit",
                "the contact is still recorded"
            );

            let swept = crate::db::open_memory().unwrap();
            let src = RefCell::new(FixtureSource::default());
            let swept_result =
                restore_unit_swept(&swept, &swept_config(), "/dev/null", "RH-DR", "RH-DR", &src);
            assert_eq!(health_rows(&swept), 1, "positive control: a backend reads");
            assert_eq!(
                dr_result.map(|r| r.slices),
                swept_result.map(|r| r.slices),
                "the health reading changes nothing about how the restore ends"
            );
        }

        /// A sweep that fails outright — every page read fails — fails
        /// nothing: the restore ends as it would have, the failed reads are
        /// journalled, and no health row claims a reading nobody got.
        #[test]
        fn a_failed_sweep_does_not_fail_the_restore() {
            let conn = crate::db::open_memory().unwrap();
            let mut failing = FixtureSource::default();
            failing.fail.extend([0x00, 0x02, 0x03, 0x2e]);
            let src = RefCell::new(failing);
            let err = restore_unit_swept(&conn, &swept_config(), "/dev/null", "RH-F", "RH-F", &src)
                .unwrap_err();
            // The same command with no drive to sweep ends with the SAME
            // error: the failed sweep contributed nothing to the outcome.
            let dr = crate::db::open_memory().unwrap();
            let unused = RefCell::new(FixtureSource::default());
            let dr_err = restore_unit_swept(
                &dr,
                &Config::default(),
                "/dev/null",
                "RH-F",
                "RH-F",
                &unused,
            )
            .unwrap_err();
            assert_eq!(err, dr_err);
            assert_eq!(health_rows(&conn), 0, "no page read, no reading");
            assert_eq!(
                journal_rows(&conn),
                4,
                "0x00 then the three fallback pages, journalled"
            );
        }

        /// `restore raw-volume`: one reading on its contact, which names no
        /// volume — so neither does the reading.
        #[test]
        fn a_restore_raw_volume_contact_takes_exactly_one_health_reading() {
            let conn = crate::db::open_memory().unwrap();
            let config = swept_config();
            let backend = lto0();
            let mam = crate::tape::mam::MamInfo::default();
            let identity = drive(Some("XYZZY_A1"));
            let src = RefCell::new(FixtureSource::default());
            let mut store = tape_labelled("RAW-HEALTH");
            let dest = TempDir::new().unwrap();
            let _ = restore_raw_volume(
                &conn,
                &mut store,
                dest.path(),
                None,
                &crate::volume::raw::RawSelection::all(),
                ContactSite::new(
                    &config,
                    Operation::RestoreRawVolume,
                    "/dev/null",
                    Medium::Observed {
                        backend: &backend,
                        mam: &mam,
                    },
                )
                .with_drive_identity(&identity)
                .with_log_source(&src),
            );
            let cid = only_contact_id(&conn);
            assert_each_page_read_once(&src.borrow().reads);
            assert_one_reading_for(&conn, cid, "restore raw-volume", None, LISTED.len());
        }

        /// `restore file` reaches the drive only through `restore`'s one
        /// drive path, whose store seam is the one place a read-path reading
        /// is taken —
        /// so one `restore file` is one contact and ONE sweep, never two.
        /// Pinned by source scan (the entry points need a drive), calibrated
        /// by finding each function first; the behaviour of the seam itself
        /// is `a_restore_unit_contact_takes_exactly_one_health_reading`.
        #[test]
        fn restore_file_takes_one_reading_through_restore_unit_not_a_second() {
            const SRC: &str = include_str!("restore.rs");
            let prod = crate::source_walk::production_text(SRC);
            assert!(prod.len() < SRC.len(), "positive control: tests split off");
            let body = |f: &str| {
                let start = prod.find(f).unwrap_or_else(|| panic!("no {f}"));
                let end = prod[start..].find("\n}\n").unwrap() + start;
                &prod[start..end]
            };
            // `restore unit` and `restore file` are one entry point
            // (`restore`, finding A2), which reaches a named volume's drive
            // through ONE path (`restore_through_drive`, issue #306), and
            // that path reaches the store seam exactly once.
            let entry = body("pub fn restore(");
            assert_eq!(
                entry.matches("restore_through_drive(").count(),
                1,
                "positive control"
            );
            let drive = body("fn restore_through_drive(");
            assert_eq!(drive.matches("restore_unit_from_bay(").count(), 1);
            // Issue #442: the seam opens the contact and ends in ONE tail,
            // `restore_unit_in_contact`, which the no-label restore ends in
            // too; the tail takes the reading.
            // ADR-0012 item 343: a contact opens through the contact runner
            // (`ContactSite::open_contact`) and is swept only where it ends
            // (`OpenContact::end`, which consumes it), so the counts of the
            // old reading helper are gone with the helper.
            let seam = body("fn restore_unit_in_contact(");
            let opener = body("fn restore_unit_from_bay(");
            assert_eq!(opener.matches(".open_contact(conn").count(), 1);
            assert_eq!(opener.matches("restore_unit_in_contact(").count(), 1);
            // The drive opening itself moved into `RestoreDrive::reach`
            // (finding A2): held to the same list, so a second sanctioned
            // contact there fails here too.
            const REQUEST: &str = include_str!("restore/request.rs");
            let request = crate::source_walk::production_text(REQUEST);
            let reach = {
                let start = request.find("fn reach<").expect("no fn reach<");
                let end = request[start..].find("\n    }\n").unwrap() + start;
                &request[start..end]
            };
            assert!(
                reach.contains("bay.load(conn"),
                "positive control: reach's body"
            );
            for (name, b) in [
                ("restore", entry),
                ("restore_through_drive", drive),
                ("RestoreDrive::reach", reach),
            ] {
                for forbidden in [
                    "collect_health",
                    "log_pages::",
                    ".open(conn",
                    ".open_contact(conn",
                    ".end(conn",
                ] {
                    assert!(
                        !b.contains(forbidden),
                        "{name} must not take its own contact or reading ({forbidden})"
                    );
                }
            }
            // Issue #480: the reading is taken where a cartridge's contact
            // is closed (`Presence::close` in supply.rs), so a cartridge
            // swapped in mid-restore has its own contact and its own reading
            // and none has two. The tail closes the last one, once.
            assert_eq!(
                seam.matches("supply.finish(").count(),
                1,
                "the tail of the seam that opens the contact closes the last cartridge's \
                 contact, which takes its one reading"
            );
            // Issue #398: a multi-unit restore is ONE contact, so its seam
            // closes ONE for the whole set — never one per unit.
            let units = body("fn restore_units_in_contact(");
            assert_eq!(units.matches("supply.finish(").count(), 1);
            let units_opener = body("fn restore_units_from_bay(");
            assert_eq!(units_opener.matches(".open_contact(conn").count(), 1);
            assert_eq!(units_opener.matches("restore_units_in_contact(").count(), 1);
            assert!(
                !units.contains("restore_unit_from_store(")
                    && !units.contains("restore_unit_in_contact("),
                "the set must not take a contact per unit"
            );
            // Issue #442: a no-label restore opens its contact before it can
            // know the volume, so it has its own two openers (unit, set) and
            // ONE closer for the refusals that come before a tail; a contact
            // ends in a tail or in the closer, never both.
            for (opener, tail) in [
                (
                    "fn restore_unit_from_loaded_bay(",
                    "restore_unit_in_contact(",
                ),
                (
                    "fn restore_units_from_loaded_bay(",
                    "restore_units_in_contact(",
                ),
            ] {
                let b = body(opener);
                assert_eq!(b.matches(".open_contact(conn").count(), 1, "{opener}");
                assert_eq!(b.matches(tail).count(), 1, "{opener}");
                assert!(b.contains("refuse_loaded_contact("), "{opener}");
            }
            const SUPPLY: &str = include_str!("restore/supply.rs");
            let supply = crate::source_walk::production_text(SUPPLY);
            assert_eq!(
                supply.matches(".close(").count(),
                3,
                "a contact is closed by the last cartridge's finish, by a cartridge leaving, or \
                 by one that failed its identity check on arrival"
            );
        }

        /// Positive control for
        /// `restore_raw_volume_contact_reflects_the_mam_read_the_cli_took`:
        /// the reason column is live on this path. With no backend
        /// configured no MAM read happens, and the contact says exactly that
        /// — by value, so the reason assertions there cannot pass on a
        /// column that is never written.
        #[test]
        fn restore_raw_volume_contact_with_no_backend_says_no_read_happened() {
            let conn = crate::db::open_memory().unwrap();
            let (outcome, cartridge, volume, backend_name, reason) =
                raw_volume_contact(&conn, &Config::default(), Medium::NoBackend);
            assert_eq!(outcome.as_deref(), Some("failed"));
            assert_eq!(cartridge, None);
            assert_eq!(volume, None);
            assert_eq!(backend_name, None);
            assert_eq!(
                reason.as_deref(),
                Some(crate::tape::contact::REASON_NO_BACKEND_CONFIGURED),
                "a NULL cartridge_id with no reason is the data loss #296 exists to stop"
            );
        }
    }
}

// The test-only modules, declared together at the end. The source scans drop
// every `#[cfg(test)]` module wherever it stands (issue #654).
#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod header_scan_tests;
#[cfg(test)]
mod heir_tests;
#[cfg(test)]
mod reader_tests;
#[cfg(test)]
pub(crate) mod repair_tests;
#[cfg(test)]
mod restore_tests;
#[cfg(test)]
mod restore_volume_tests;
#[cfg(test)]
mod short_ending_tests;
#[cfg(test)]
mod span_restore_tests;
#[cfg(test)]
mod utf8_tests;
