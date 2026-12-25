//! What is left of a restore after its slices are read and tar has run, and
//! how another copy of the same version fills it (ADR-0012 items 101, 102,
//! 255 and 260, issue #480; `volume-format-v3.md` §7.1, "The repair").
//!
//! # What was lost
//!
//! A restore that read every slice whole, fed every member and found every
//! restored file as the file table says it should be lost nothing, and costs
//! nothing here. Otherwise the restore's [`super::reader::Outcome`] names the
//! loss, path by path: a member left out because a slice (or a part of one)
//! could not be given, a member whose bytes did not hash as the table says,
//! a file tar did not make or made wrong. The holes themselves say the loss
//! was not of the restore's making.
//!
//! # The repair
//!
//! Two copies of one version may come from different stagings: different
//! stage sets, so different slices and different slice hashes, which slice
//! substitution cannot match, while the files are the same, because staging
//! records every file's sha256 for the version and refuses a re-stage whose
//! hashes disagree. So the lost files are restored from another copy of the
//! SAME unit and the SAME version, and only those paths, reading only the
//! slices that hold them through that stage set's own file table. Each file
//! taken is checked against the version's recorded sha256 and kept only if
//! it matches: a file that does not is said so and not kept. Other versions
//! are never a source, even where a file is unchanged.
//!
//! **A range is a source** for the files whose slices it holds whole (item
//! 260, which replaces item 143): the files of the copy's table that
//! [`crate::volume::filetable::held_whole`] says the range holds are taken
//! from it, and the rest are not asked of it.
//!
//! The cartridge is asked for as in substitution (by label and chip serial;
//! with no terminal, refused by name, listing the holders), and the copies
//! are tried in turn until the unit is whole or none is left.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::supply::{Changed, Damage, Supply};
use super::*;
use crate::crypto::identity::AnyIdentity;
use crate::volume::filetable::{self, Row};
use crate::volume::slice_holders::{self, StageCopy, StageHolder, Standing};

/// What the extract left, handed to [`finish`].
pub(super) struct Extracted {
    /// Where tar wrote: the destination for a unit, the extract directory
    /// for one file.
    pub root: PathBuf,
    /// The members that are not there as the table says, by path, and why.
    pub lost: BTreeMap<String, String>,
    /// The slices this restore had holes in, or could not prove.
    pub holes: Vec<Damage>,
    /// `restore file`: the directory the operator named. `root` is then a
    /// scratch directory that is removed when the restore fails, so the
    /// verdict names this one, where nothing was placed (review 15 #45).
    pub placed_in: Option<PathBuf>,
    /// The restore was given `--overwrite`: a member never fed leaves whatever was at
    /// its path before (review 15 #45).
    pub overwrite: bool,
}

/// Everything [`finish`] needs that the restore already knows.
pub(super) struct Finish<'x> {
    pub conn: &'x Connection,
    pub config: &'x Config,
    pub identities: &'x [AnyIdentity],
    pub unit_name: &'x str,
    pub version: i64,
    pub stage_set_id: i64,
    /// The file table of the stage set the restore read: what the version's
    /// files are recorded to be, whichever copy supplies them.
    pub rows: &'x [Row],
}

/// What the fill did and could not do.
#[derive(Default)]
struct Notes {
    /// Files taken from another copy and verified.
    filled: Vec<(String, String)>,
    /// Files a copy offered that did not match the recorded checksum.
    rejected: Vec<String>,
    /// Copies that could not be read or asked for.
    unavailable: Vec<String>,
    /// The unit's root member, as a copy gave it, when the root was lost and
    /// is filled: the restore gives the destination its metadata from it.
    root: Option<Vec<u8>>,
}

/// What [`finish`] filled.
#[derive(Default)]
pub(super) struct Filled {
    /// The files taken from another copy: path, and where from and how.
    pub files: Vec<(String, String)>,
    /// The unit's root member's bytes, when the root was among them.
    pub root: Option<Vec<u8>>,
}

/// The restore's end: nothing lost, or the loss filled from another copy, or
/// an error naming what is still lost. Returns the files filled, and the
/// root member's bytes when the root was among them.
pub(super) fn finish(
    ctx: &Finish<'_>,
    supply: &mut Supply<'_, '_, '_>,
    ex: &Extracted,
) -> Result<Filled> {
    let mut lost = ex.lost.clone();
    progress::log(&format!(
        "restore of unit \"{}\" v{}: {} file(s) damaged or missing after the extract; {} slice(s) \
         with holes or unproven",
        ctx.unit_name,
        ctx.version,
        lost.len(),
        ex.holes.len()
    ));
    if lost.is_empty() {
        if !ex.holes.is_empty() {
            warn!(
                "the slices that had holes or could not be proven held nothing this version's \
                 files needed, and every file restored matched the table's checksum; the \
                 restore is whole"
            );
        }
        return Ok(Filled::default());
    }

    let mut notes = Notes::default();
    let subject = supply_subject(ctx);
    let outcome = fill(ctx, supply, ex, &mut lost, &mut notes);
    supply.set_subject(subject);
    outcome?;
    if lost.is_empty() {
        return Ok(Filled {
            files: notes.filled,
            root: notes.root,
        });
    }
    Err(incomplete(ctx, ex, &lost, &notes))
}

fn supply_subject(ctx: &Finish<'_>) -> String {
    format!("unit \"{}\" v{}", ctx.unit_name, ctx.version)
}

/// Fill `lost` from the other copies of the version, one after another.
fn fill(
    ctx: &Finish<'_>,
    supply: &mut Supply<'_, '_, '_>,
    ex: &Extracted,
    lost: &mut BTreeMap<String, String>,
    notes: &mut Notes,
) -> Result<()> {
    let snapshot_id: i64 = ctx.conn.query_row(
        "SELECT snapshot_id FROM stage_sets WHERE id = ?1",
        params![ctx.stage_set_id],
        |r| r.get(0),
    )?;
    let mut copies =
        slice_holders::other_copies_of_version(ctx.conn, snapshot_id, ctx.stage_set_id)?;
    // A copy on an in-service volume before one only a quarantined volume holds.
    copies.sort_by_key(|c| {
        c.holders
            .iter()
            .all(|h| h.standing == Standing::Quarantined)
    });
    for copy in &copies {
        if lost.is_empty() {
            break;
        }
        crate::signal::check(|| {
            format!(
                "restore of unit \"{}\" v{} stopped while filling its lost files from another \
                 copy",
                ctx.unit_name, ctx.version
            )
        })?;
        // Every holder of the copy in turn (item 347 R6): one the operator
        // went on without, one that holds none of the lost files whole, or
        // one that could not be read leads to the next.
        for holder in holders_in_order(supply, copy) {
            if lost.is_empty() {
                break;
            }
            // Without a person at the terminal no other cartridge is had:
            // the refusal lists every holder, once.
            let unattended_swap =
                Some(holder.volume_id) != supply.here_volume() && !supply.attended();
            match fill_from(ctx, supply, ex, copy, holder, lost, notes) {
                // A whole holder read: the copy's other holders hold the same
                // slices.
                Ok(Tried::Read) if !holder.range => break,
                Ok(Tried::Read | Tried::Passed) => {}
                Ok(Tried::NoTable) => break,
                // The operator gave the restore up at the prompt (R13): no
                // other holder or copy is asked for, and the restore ends
                // INCOMPLETE, naming the files still lost.
                Ok(Tried::Stopped(e)) => {
                    notes.unavailable.push(format!(
                        "{} (stage set {}): {e}",
                        holder.label, copy.stage_set_id
                    ));
                    return Ok(());
                }
                Ok(Tried::NotLoaded(e)) => {
                    if matches!(e, TapectlError::Interrupted(_)) {
                        return Err(e);
                    }
                    notes.unavailable.push(format!(
                        "{} (stage set {}): {e}",
                        holder.label, copy.stage_set_id
                    ));
                    break;
                }
                Err(e) => {
                    if matches!(e, TapectlError::Interrupted(_)) {
                        return Err(e);
                    }
                    warn!(stage_set = copy.stage_set_id, volume = %holder.label, error = %e, "cannot fill from this copy");
                    notes.unavailable.push(format!(
                        "{} (stage set {}): {e}",
                        holder.label, copy.stage_set_id
                    ));
                    if unattended_swap {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// What asking one holder of a copy came to.
enum Tried {
    /// Its slices that hold the lost files were read.
    Read,
    /// Nothing was read from it: it holds none of the lost files (whole), or
    /// the operator went on without it.
    Passed,
    /// The copy has no file table in this catalog: none of its holders can
    /// be read.
    NoTable,
    /// Its cartridge was not had, for a reason other than a stop: the copy's
    /// other holders are not asked.
    NotLoaded(TapectlError),
    /// The operator gave the restore up at the prompt for its cartridge: no
    /// other holder, and no other copy, is asked for.
    Stopped(TapectlError),
}

/// The holders to read `copy` from, in turn: the one in the drive first if
/// it holds the copy, then the others in the catalog's order (in-service
/// before quarantined, whole before range).
fn holders_in_order<'c>(supply: &Supply<'_, '_, '_>, copy: &'c StageCopy) -> Vec<&'c StageHolder> {
    let here = supply.here_volume();
    let (mut first, rest): (Vec<&StageHolder>, Vec<&StageHolder>) =
        copy.holders.iter().partition(|h| Some(h.volume_id) == here);
    first.extend(rest);
    first
}

#[allow(clippy::too_many_arguments)]
fn fill_from(
    ctx: &Finish<'_>,
    supply: &mut Supply<'_, '_, '_>,
    ex: &Extracted,
    copy: &StageCopy,
    holder: &StageHolder,
    lost: &mut BTreeMap<String, String>,
    notes: &mut Notes,
) -> Result<Tried> {
    let positions = get_write_positions(ctx.conn, copy.stage_set_id, &holder.label)?;
    if positions.is_empty() {
        return Ok(Tried::Passed);
    }
    // That copy's own file table: its slices are cut differently from the
    // restore's, and only its table says which hold which file.
    let rows = stage_files::load(ctx.conn, copy.stage_set_id)?;
    if rows.is_empty() {
        notes.unavailable.push(format!(
            "{} (stage set {}) has no file table in this catalog, and a copy is read by its table",
            holder.label, copy.stage_set_id
        ));
        return Ok(Tried::NoTable);
    }
    let facts = stage_facts(ctx.conn, copy.stage_set_id, &rows)?;
    let wanted_owned: Vec<String> = lost.keys().cloned().collect();
    let wanted: Vec<&str> = wanted_owned.iter().map(String::as_str).collect();
    let mut members = filetable::select(&rows, &wanted);
    if holder.range {
        // Item 260: a range is a source for the files whose slices it holds
        // whole, and for no other.
        let present: BTreeSet<u64> = positions
            .iter()
            .filter_map(|wp| u64::try_from(wp.slice_number).ok())
            .collect();
        let held: BTreeSet<&str> = filetable::held_whole(&rows, facts.slice_size, &present)
            .into_iter()
            .map(|r| r.path.as_str())
            .collect();
        members.retain(|r| held.contains(r.path.as_str()));
    }
    // Only the lost paths matter of what `select` brought (a folder's
    // contents, a hard link's target).
    let asked: BTreeSet<&str> = wanted.iter().copied().collect();
    if !members.iter().any(|m| asked.contains(m.path.as_str())) {
        if holder.range {
            notes.unavailable.push(format!(
                "{} (stage set {}) holds only a range of this version, and none of the lost \
                 files lies whole in it",
                holder.label, copy.stage_set_id
            ));
        }
        return Ok(Tried::Passed);
    }
    let needed = filetable::slices_of(members.iter().copied(), facts.slice_size);
    let subset: Vec<WritePositionInfo> = positions
        .into_iter()
        .filter(|wp| u64::try_from(wp.slice_number).is_ok_and(|n| needed.contains(&n)))
        .collect();

    if Some(holder.volume_id) != supply.here_volume() {
        if !supply.attended() {
            let list: Vec<String> = copy
                .holders
                .iter()
                .map(|h| {
                    format!(
                        "{} ({})",
                        h.label,
                        slice_holders::shelf_of(ctx.conn, h.volume_id, &h.label).describe()
                    )
                })
                .collect();
            return Err(TapectlError::Other(format!(
                "{} lost file(s) can be filled from another copy of this version, held by {}, \
                 and tapectl swaps no cartridge without a person at the terminal (--yes cannot \
                 load one): run it from a terminal and it will ask for that cartridge, or \
                 restore the lost files from it one path at a time with `tapectl restore file \
                 {} <path> --from <volume> --version {} --to <dir>`",
                lost.len(),
                list.join(", "),
                ctx.unit_name,
                ctx.version
            )));
        }
        let why = format!(
            "{} file(s) of unit \"{}\" v{} are damaged or missing after the restore, and this \
             copy of the same version holds the same files.",
            lost.len(),
            ctx.unit_name,
            ctx.version
        );
        match supply.ensure_loaded(
            holder.volume_id,
            &holder.label,
            holder.standing == Standing::Quarantined,
            why,
            "the same files",
            Some("go without it (those files stay damaged or missing)"),
        ) {
            Ok(Changed::Loaded) => {}
            Ok(Changed::Declined) => return Ok(Tried::Passed),
            Ok(Changed::Stopped(e)) => return Ok(Tried::Stopped(e)),
            Err(e) => return Ok(Tried::NotLoaded(e)),
        }
    }

    // Read the slices that hold the lost paths through that copy's table
    // into a directory of their own, and keep what verifies. The directory
    // is hidden, under the destination root and so on the destination's own
    // filesystem (ADR-0012 item 304, #594 4-6): installing from it is a
    // rename, which keeps owner, times, extended attributes and ACL, and no
    // copy across filesystems ever installs a repaired file. `--scratch` is
    // not used: it is for `restore file`'s extraction alone. Removed when
    // the repair ends, whichever way it ends.
    // The destination's folders a tar run sealed (a recorded mode without
    // owner write) are opened for the repair's own directory and each file it
    // installs, and given their mode back after that directory is removed:
    // `opened` is declared first, so it is dropped last (review 15 B4a-2).
    // It keeps the time of every folder the repair writes into, the root
    // among them, and puts it back at the end (review 16 RR-2).
    let mut opened = super::opened::Opened::keeping_times();
    opened.open_dir(&ex.root);
    let (dir, _name) = make_repair_dir(&ex.root, &member_names(ctx.rows))?;
    let _dir = super::RestoreScratch(dir.clone());
    supply.set_subject(format!(
        "unit \"{}\" v{} (the copy of stage set {})",
        ctx.unit_name, ctx.version, copy.stage_set_id
    ));
    // Item 298: the warning covers every slice the restore reads, and this
    // copy's slices may be larger than the restoring staging's (#594 C-3).
    if let Some(line) = restore_memory_warning(
        subset
            .iter()
            .map(|wp| wp.size_bytes.max(0) as u64)
            .max()
            .unwrap_or(0),
        facts.compression.is_some(),
        crate::staging::jobs::mem_available(),
    ) {
        progress::say(&line);
    }
    let damage_before = supply.damage.len();
    let out = dir.join("out");
    let job = reader::Job {
        unit_name: ctx.unit_name,
        members: &members,
        slice_size: facts.slice_size,
        compression: facts.compression,
        positions: &subset,
        unheld: &BTreeMap::new(),
        offsets: &facts.offsets,
        identities: ctx.identities,
        tar_binary: &ctx.config.tar.binary,
        dest: &out,
        // `restore file`: nothing was placed in the directory the operator
        // named; `restore unit`: the destination the first pass restored
        // into. Never `out`, which is removed (review 15 delta w1-tape-1).
        placed_in: ex.placed_in.as_deref(),
        repair_of: Some(&ex.root),
        overwrite: false,
        // The copy's own root member is kept, for a lost `.` of the
        // destination (item 306: the root is a member, so it can be lost).
        root_metadata: true,
        file_check: true,
    };
    let mut scratch_trace = RestoreTrace::default();
    let phase = progress::phase("fill-read", None);
    let read = reader::run(&job, supply, &mut scratch_trace);
    phase.done();
    // Holes in this copy only cost the files they fall in: the table's
    // checksums below decide which. They are not the restore's damage.
    supply.damage.truncate(damage_before);
    let read = read?;

    let by_path: HashMap<&str, &Row> = ctx.rows.iter().map(|r| (r.path.as_str(), r)).collect();
    // Folders the copy gave, `(copy's folder, destination)`: their recorded
    // metadata is applied once everything under them is in (restore-6).
    let mut folders: Vec<(fs::Metadata, PathBuf)> = Vec::new();
    // Hard links the copy gave, `(destination of the name, destination of its
    // target)`: each is made a link again once every path is in (#594 4-6).
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    // Moving a file out of a folder needs that folder writable, and the copy's
    // tar made each with its recorded mode (a 0555 folder holds files it
    // cannot give up): the folders' recorded metadata is taken first, the
    // folders are opened to their owner, and the recorded metadata is what
    // the destination's folders are given at the end.
    let folder_meta = folder_metadata(&out);
    super::make_removable(&out);
    for path in &wanted {
        let source = out.join(crate::volume::index::on_disk(path));
        if read.lost.contains_key(*path) || fs::symlink_metadata(&source).is_err() {
            continue;
        }
        match verified(&source, by_path.get(*path).copied()) {
            Ok(how) => {
                let dest = ex.root.join(crate::volume::index::on_disk(path));
                // One path that cannot be put in place does not end the
                // fill: it stays lost, with the reason, and the others go on.
                opened.open_parents(&ex.root, &dest);
                if let Err(e) = install_under(&ex.root, &source, &dest) {
                    warn!(file = %path, volume = %holder.label, "cannot be installed: {e}");
                    if let Some(why) = lost.get_mut(*path) {
                        why.push_str(&format!(
                            "; the copy on {} holds it, but it could not be put in place: {e}",
                            holder.label
                        ));
                    }
                    continue;
                }
                if let Some(row) = by_path.get(*path) {
                    match (&row.kind, row.link.as_deref()) {
                        (Kind::Folder, _) => {
                            if let Some(m) = folder_meta.get(&source) {
                                folders.push((m.clone(), dest));
                            }
                            // The unit's root (`.`) is given its recorded
                            // metadata at the restore's very end, from the
                            // member's own bytes, once this repair's hidden
                            // directory is gone from it (item 303).
                            if *path == "." {
                                notes.root = read.root.clone();
                            }
                        }
                        (Kind::HardLink, Some(target)) => {
                            links.push((dest, ex.root.join(crate::volume::index::on_disk(target))))
                        }
                        _ => {}
                    }
                }
                supply.note_here(format!(
                    "supplied {path} of unit \"{}\" v{} for the restore",
                    ctx.unit_name, ctx.version
                ));
                info!(file = %path, stage_set = copy.stage_set_id, volume = %holder.label, "file filled from another copy ({how})");
                lost.remove(*path);
                notes
                    .filled
                    .push(((*path).to_string(), format!("{}, {how}", holder.label)));
            }
            Err(why) => {
                warn!(file = %path, stage_set = copy.stage_set_id, volume = %holder.label, "{why}");
                notes.rejected.push(format!(
                    "{path}: the copy on {} does not match the version's recorded checksum ({why}); not kept",
                    holder.label
                ));
            }
        }
    }
    // A hard link is a link again (item 256): the name the copy gave came out
    // as a file of its own, which the copy's tar had linked to a target that
    // stays in the scratch directory. A target that is not in the destination
    // (it is still lost) leaves the name a verified file of its own.
    for (dest, target) in &links {
        if let Err(e) = relink(dest, target) {
            warn!(file = %dest.display(), "could not be made a hard link to {}: {e}", target.display());
        }
    }
    // The folders last, the deepest first, so a folder whose mode forbids
    // writing has received its files and its own time is not moved by them.
    folders.sort_by_key(|(_, dest)| std::cmp::Reverse(dest.components().count()));
    for (meta, dest) in &folders {
        // Its recorded metadata is what it keeps.
        opened.forget(dest);
        if let Err(e) = apply_folder_metadata(meta, dest) {
            warn!(folder = %dest.display(), "the copy's metadata could not be set on the folder: {e}");
        }
    }
    Ok(Tried::Read)
}

/// The metadata of every folder under `root`, as the copy's tar made them.
fn folder_metadata(root: &Path) -> HashMap<PathBuf, fs::Metadata> {
    let mut out = HashMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(m) = fs::symlink_metadata(&path) {
                if m.is_dir() {
                    out.insert(path.clone(), m);
                    pending.push(path);
                }
            }
        }
    }
    out
}

/// Give the folder `dest` the mode, owner and modification time the copy
/// recorded for it, `meta` (restore-6): what tar would have set had the folder's own
/// member come through. The owner is set where the process may (a failed
/// chown for want of permission is not an error), then the mode, since a
/// chown can clear bits.
fn apply_folder_metadata(meta: &fs::Metadata, dest: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match std::os::unix::fs::chown(dest, Some(meta.uid()), Some(meta.gid())) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(e) => return Err(e.into()),
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
    fs::File::open(dest)?.set_modified(meta.modified()?)?;
    Ok(())
}

/// Whether the file at `source` is what the version's table records for it:
/// the sha256 of a regular file or a hard link's content. `Ok` says how it
/// was checked; `Err` why it was refused.
fn verified(source: &Path, expected: Option<&Row>) -> std::result::Result<String, String> {
    let Some(expected) = expected else {
        return Err("the version's table records nothing for this path".to_string());
    };
    match expected.kind {
        Kind::File | Kind::HardLink => {
            let Some(want) = expected.sha256 else {
                return Err("the table records no checksum for it".to_string());
            };
            let got = super::reader::hash_file(source).map_err(|e| e.to_string())?;
            if got == want {
                Ok("sha256 matches".to_string())
            } else {
                Err(format!(
                    "sha256 {} where {} is recorded",
                    crate::db::files::sha256_to_hex(&got),
                    crate::db::files::sha256_to_hex(&want)
                ))
            }
        }
        Kind::Symlink => {
            // The table does not state a link's target (it is in the
            // stream, which the copy's own tar carried): present is all
            // that can be said of it.
            fs::read_link(source).map_err(|e| e.to_string())?;
            Ok("a link, as the copy's stream carried it".to_string())
        }
        Kind::Folder | Kind::Fifo | Kind::CharDevice | Kind::BlockDevice => {
            Ok("present".to_string())
        }
    }
}

/// Make `dest`, a regular file the repair installed, a hard link to `target`
/// in the destination, when `target` is a regular file there that is not
/// already the same file. Made beside `dest` and renamed over it, so a failure
/// leaves `dest` as it was.
fn relink(dest: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Ok(t) = fs::symlink_metadata(target) else {
        return Ok(());
    };
    let d = fs::symlink_metadata(dest)?;
    if !t.is_file() || !d.is_file() || (t.dev(), t.ino()) == (d.dev(), d.ino()) {
        return Ok(());
    }
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".tapectl-relink");
    let tmp = dest.with_file_name(name);
    if fs::symlink_metadata(&tmp).is_ok() {
        fs::remove_file(&tmp)?;
    }
    fs::hard_link(target, &tmp)?;
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// [`install`] into the destination `root`: a path whose parent, at any depth
/// below `root`, is a symbolic link is refused, never followed out of the
/// destination (#594 C4). A restore's tar replaces such a link where
/// its folder's member comes through, and refuses to go through one where it
/// does not; the repair holds to the same. The link is the leaf of a path
/// that is itself being installed (a lost folder over it) only by that path's
/// own turn, which comes first.
fn install_under(root: &Path, source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent().and_then(|p| p.strip_prefix(root).ok()) {
        let mut at = root.to_path_buf();
        for component in parent.components() {
            at.push(component);
            if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(TapectlError::Other(format!(
                    "{} is a symbolic link in the destination, and the repair does not follow \
                     it out of the destination",
                    at.display()
                )));
            }
        }
    }
    install(source, dest)
}

/// Put the verified file where the damaged one is: replacing only that path.
///
/// A folder is not moved and nothing is unlinked in its place (#584): the
/// copy's folder holds its whole subtree, and each lost path under it is
/// installed by its own turn. A folder that is already there is left as it
/// is; one that is not is made, with the copy's permission bits and the
/// owner's write and search bits besides, so the files that follow can be
/// installed in it; [`apply_folder_metadata`] gives it its recorded mode,
/// owner and time after they are (tar sets a folder's mode last for the same
/// reason). A file over a folder in the destination is refused, never
/// removed: nothing is deleted from the destination but a file or a link.
fn install(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        match fs::symlink_metadata(dest) {
            Ok(m) if m.is_dir() => return Ok(()),
            Ok(_) => fs::remove_file(dest)?,
            Err(_) => {}
        }
        fs::create_dir(dest)?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            dest,
            fs::Permissions::from_mode(meta.permissions().mode() | 0o700),
        )?;
        return Ok(());
    }
    if let Ok(m) = fs::symlink_metadata(dest) {
        if m.is_dir() {
            return Err(TapectlError::Other(
                "a folder is there, and a file is not put over it".to_string(),
            ));
        }
        fs::remove_file(dest)?;
    }
    // Always a rename: the repair builds on the destination's filesystem
    // (item 304). A rename that fails is a failure of this path, said, never
    // a copy that would drop the file's owner, times and attributes.
    fs::rename(source, dest).map_err(|e| {
        TapectlError::Other(format!(
            "cannot move the repaired file into place ({e}); the repair builds on the \
             destination's own filesystem, so this is not a cross-filesystem move"
        ))
    })
}

/// The hidden directory's name stem; `-N` follows ([`repair_dir_name`]).
const REPAIR_DIR: &str = ".tapectl-repair-tmp";

/// The `n`th name the repair's hidden directory may take.
pub(super) fn repair_dir_name(n: u32) -> String {
    format!("{REPAIR_DIR}-{n}")
}

/// The first path component of every path of the version's table: the names a
/// restored member may take in the destination's root.
fn member_names(rows: &[Row]) -> std::collections::HashSet<String> {
    rows.iter()
        .map(|r| r.path.split('/').next().unwrap_or_default().to_string())
        .collect()
}

/// Make the repair's hidden directory in `root`, mode 0700, and return it with
/// its name. The name is the first of [`repair_dir_name`] that is neither a
/// first component of a path of the version (`members`: no member can be
/// named like it, so nothing the repair installs later lands in it or
/// replaces it) nor anything already in `root` (`create_dir` is atomic: an
/// entry that is there is never taken, never removed).
pub(super) fn make_repair_dir(
    root: &Path,
    members: &std::collections::HashSet<String>,
) -> Result<(PathBuf, String)> {
    use std::os::unix::fs::DirBuilderExt;
    for n in 0.. {
        let name = repair_dir_name(n);
        if members.contains(&name) {
            continue;
        }
        let at = root.join(&name);
        match fs::DirBuilder::new().mode(0o700).create(&at) {
            Ok(()) => return Ok((at, name)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(TapectlError::Other(format!(
                    "cannot make the repair's directory {} on the destination's filesystem: {e}",
                    at.display()
                )))
            }
        }
    }
    unreachable!("the names are endless")
}

/// The error for a restore that is still short of files.
fn incomplete(
    ctx: &Finish<'_>,
    ex: &Extracted,
    lost: &BTreeMap<String, String>,
    notes: &Notes,
) -> TapectlError {
    const SHOWN: usize = 40;
    let mut lines = vec![format!(
        "restore of unit \"{}\" v{} into {} is INCOMPLETE",
        ctx.unit_name,
        ctx.version,
        ex.placed_in.as_deref().unwrap_or(&ex.root).display()
    )];
    for h in &ex.holes {
        lines.push(format!("  {}", h.describe()));
    }
    if !lost.is_empty() {
        lines.push(format!("  {} file(s) damaged or missing:", lost.len()));
        for (path, why) in lost.iter().take(SHOWN) {
            lines.push(format!("    {path} ({why})"));
        }
        if lost.len() > SHOWN {
            lines.push(format!(
                "    ... and {} more (all are in the session log)",
                lost.len() - SHOWN
            ));
        }
        for (path, why) in lost {
            progress::log(&format!("lost: {path} ({why})"));
        }
    }
    for r in &notes.rejected {
        lines.push(format!("  {r}"));
    }
    for u in &notes.unavailable {
        lines.push(format!("  another copy could not be used: {u}"));
    }
    if !notes.filled.is_empty() {
        lines.push(format!(
            "  {} file(s) were filled from another copy",
            notes.filled.len()
        ));
    }
    let not_set = lost
        .values()
        .filter(|why| why.starts_with(super::reader::FOLDER_NOT_SET))
        .count();
    if not_set > 0 {
        lines.push(match &ex.placed_in {
            Some(_) => "  Run the same command again.".to_string(),
            None => format!(
                "  {not_set} folder(s) are there without their recorded mode, owner and time: \
                 run the same command again{} and they are set.",
                if ex.overwrite {
                    ""
                } else {
                    " with --overwrite"
                }
            ),
        });
    }
    let what_stays = match &ex.placed_in {
        Some(dir) => format!(
            "Nothing was placed in {}: the file did not pass, and the scratch directory it was \
             extracted into is removed.",
            dir.display()
        ),
        None if ex.overwrite => "Everything else was restored and stays; a file that failed \
             its check is left as it was written, so do not trust it, and under --overwrite, a \
             path left out may still hold the file that was there before, which is not this \
             version's."
            .to_string(),
        None => "Everything else was restored and stays; a file that failed its check is left \
             as it was written, so do not trust it, and the files left out are not in the \
             destination."
            .to_string(),
    };
    lines.push(format!(
        "  {what_stays} \
         tapectl has no command that repairs a restore from a list: a file comes from another \
         copy of this version with `tapectl restore file {unit} <path> --from <volume> \
         --version {version} --to <dir>` (one path at a time; the file is placed by its own \
         name in <dir>), and `tapectl catalog locate {unit}` lists the volumes that hold the \
         unit.",
        unit = ctx.unit_name,
        version = ctx.version,
    ));
    TapectlError::Other(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    fn row(kind: Kind, path: &str, sha: Option<[u8; 32]>) -> Row {
        Row {
            kind,
            slice: 1,
            start: 0,
            end: 1024,
            size: 5,
            sha256: sha,
            path: path.into(),
            link: None,
        }
    }

    /// A file is checked against the checksum the version's table records.
    #[test]
    fn a_file_is_checked_against_its_recorded_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, b"alpha").unwrap();
        let want: [u8; 32] = sha2::Sha256::digest(b"alpha").into();
        assert_eq!(
            verified(&file, Some(&row(Kind::File, "f", Some(want)))).as_deref(),
            Ok("sha256 matches")
        );
        let other: [u8; 32] = sha2::Sha256::digest(b"beta").into();
        let why = verified(&file, Some(&row(Kind::File, "f", Some(other)))).unwrap_err();
        assert!(
            why.contains("sha256") && why.contains("is recorded"),
            "{why}"
        );
        assert!(verified(&file, Some(&row(Kind::File, "f", None))).is_err());
        assert!(verified(&file, None).is_err());
    }

    /// A hard link's name is checked by its content, against the sha256 its
    /// row states (its target's).
    #[test]
    fn a_hard_links_name_is_checked_by_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("h");
        fs::write(&file, b"alpha").unwrap();
        let want: [u8; 32] = sha2::Sha256::digest(b"alpha").into();
        assert!(verified(&file, Some(&row(Kind::HardLink, "h", Some(want)))).is_ok());
        let other: [u8; 32] = sha2::Sha256::digest(b"beta").into();
        assert!(verified(&file, Some(&row(Kind::HardLink, "h", Some(other)))).is_err());
    }

    /// #584: a folder is never unlinked and never moved with its subtree. One
    /// that is there (the unit's root `.` among them) is left as it is, and
    /// the paths under it are installed by their own turns; one that is not
    /// there is made empty.
    #[test]
    fn a_folder_is_left_or_made_and_never_unlinked_or_moved_whole() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir_all(out.join("d")).unwrap();
        fs::write(out.join("d/x"), b"from the copy").unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/keep"), b"keep").unwrap();

        // The unit's root, which exists.
        install(&out, &root.join(".")).expect("the root is left as it is");
        assert_eq!(fs::read(root.join("d/keep")).unwrap(), b"keep");
        assert!(!root.join("d/x").exists(), "its subtree is not moved in");

        // A folder that exists keeps what is in it.
        install(&out.join("d"), &root.join("d")).expect("an existing folder is left");
        assert_eq!(fs::read(root.join("d/keep")).unwrap(), b"keep");
        assert!(!root.join("d/x").exists());

        // A folder that is not there is made, empty: its files come later.
        fs::set_permissions(
            out.join("d"),
            std::os::unix::fs::PermissionsExt::from_mode(0o555),
        )
        .unwrap();
        install(&out.join("d"), &root.join("e")).expect("a missing folder is made");
        assert!(root.join("e").is_dir());
        assert_eq!(fs::read_dir(root.join("e")).unwrap().count(), 0);
        fs::write(out.join("f"), b"file").unwrap();
        install(&out.join("f"), &root.join("e/f")).expect("a file goes in the made folder");
        assert_eq!(fs::read(root.join("e/f")).unwrap(), b"file");
        fs::set_permissions(
            out.join("d"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }

    /// #594 C4: with `--overwrite` into a destination that already holds a
    /// symbolic link where a folder of the version goes, a path under it is
    /// not installed through the link, out of the destination.
    #[test]
    fn a_path_under_a_symbolic_link_in_the_destination_is_not_installed_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        fs::write(&from, b"good").unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("x")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("x/deep")).unwrap();
        // The control: `install` alone goes through the link.
        install(&from, &root.join("a/b")).unwrap();
        assert!(outside.join("b").exists(), "install follows the link");
        fs::remove_file(outside.join("b")).unwrap();
        for path in ["a/b", "x/deep/c"] {
            let err = install_under(&root, &from, &root.join(path)).unwrap_err();
            assert!(err.to_string().contains("symbolic link"), "{err}");
        }
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing went out of the destination"
        );
        // Positive control: a real folder is installed into, and the link
        // itself is replaced by a folder's own turn.
        fs::write(&from, b"good").unwrap();
        install_under(&root, &from, &root.join("x/ok")).unwrap();
        assert_eq!(fs::read(root.join("x/ok")).unwrap(), b"good");
        fs::create_dir(dir.path().join("dirsrc")).unwrap();
        install_under(&root, &dir.path().join("dirsrc"), &root.join("a")).unwrap();
        assert!(fs::symlink_metadata(root.join("a")).unwrap().is_dir());
        fs::write(&from, b"good").unwrap();
        install_under(&root, &from, &root.join("a/b")).unwrap();
        assert_eq!(fs::read(root.join("a/b")).unwrap(), b"good");
    }

    /// A verified file replaces only the damaged path, and a path under a
    /// folder the restore never made gets its folder.
    #[test]
    fn an_installed_file_replaces_only_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        fs::write(&from, b"good").unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("d/bad"), b"BAD").unwrap();
        fs::write(root.join("d/keep"), b"keep").unwrap();
        install(&from, &root.join("d/bad")).unwrap();
        assert_eq!(fs::read(root.join("d/bad")).unwrap(), b"good");
        assert_eq!(fs::read(root.join("d/keep")).unwrap(), b"keep");
        fs::write(&from, b"deep").unwrap();
        install(&from, &root.join("e/f/g")).unwrap();
        assert_eq!(fs::read(root.join("e/f/g")).unwrap(), b"deep");
    }
}
