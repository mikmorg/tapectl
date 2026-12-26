//! The archive pass of `stage create` on GNU tar (`volume-format-v3.md` §3;
//! ADR-0012 items 253, 254, 265, 270, 272, 274, 277, 283 to 287; the plan's
//! T4.5, D3, D12, D15, D22; invariants 5, 7, 11, 13).
//!
//! - [`scan`]: the snapshot's own entries, in bytewise path order (never a
//!   new walk), each looked at on disk before tar runs: its kind, its
//!   device, inode, size, mtime and ctime, and whether it has an ACL
//!   (step 3).
//! - [`StageSink`]: the stream reader's sink. Each member goes to the
//!   cutter (`staging::cut`), which places it in a slice; each slice goes
//!   through `files::SliceWriter` (packed alone when the staging is
//!   compressed, then age-encrypted, both in memory) and is recorded once
//!   its file is synced. Each checked member's row is kept for the file
//!   table.
//! - [`Encrypting`] and [`Route`] (#601): the slices' packing and encryption
//!   on a thread of their own, each slice's file written and synced on
//!   another, while the reader reads, checks and cuts the stream on the
//!   calling thread and records the slices there, in slice order. The cut,
//!   the rows and the id map never leave the reader, so they are what the
//!   serial staging made by construction; the slices' bytes are the same
//!   because each slice's cut reaches its packer and age stream whole and in
//!   order, and neither depends on how its writes are blocked (#601's
//!   design note). [`Route::inline`] is that serial staging, kept as the
//!   baseline the tests hold the threads to.
//! - [`recheck`]: after tar, each entry against what [`scan`] saw; a file
//!   inside the racy window is hashed from disk and compared with the
//!   stream's hash (step 5).

use std::collections::VecDeque;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::sync::{mpsc, Arc};

use rusqlite::{params, Connection};

use super::cut::{Cutter, Slices};
use super::files::{
    packed_bound, Block, Budget, Sealing, Shared, SliceWriter, StagingDir, CIPHER_BUDGET,
    PLAIN_BUDGET,
};
use super::pack::Packing;
use super::validate::{changed_while_staging, hash_source_file, now_ns, Seen, RACY_WINDOW_NS};
use crate::db::busy::BusyPolicy;
use crate::db::files::FileKind;
use crate::error::{Result, TapectlError};
use crate::tar::{AclOnDisk, Listed, Sink};
use crate::volume::filetable::{Kind, Row};

/// One entry of the list tar is given, and what it was on disk before tar
/// ran.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) listed: Listed,
    pub(crate) seen: Seen,
}

/// What [`scan`] saw.
#[derive(Debug)]
pub(crate) struct Scan {
    pub(crate) entries: Vec<Entry>,
    /// When the scan began, in ns since the epoch, on the clock file times
    /// are stamped with: the racy window is measured from it.
    pub(crate) started_ns: i128,
}

impl Scan {
    /// The paths, in the list's order, for `tar::write_list`.
    ///
    /// Each is the name's own bytes (the entries hold the escaped form,
    /// ADR-0012 item 297): tar is given what is on disk.
    pub(crate) fn paths(&self) -> Vec<std::path::PathBuf> {
        self.entries
            .iter()
            .map(|e| on_disk(&e.listed.path))
            .collect()
    }
}

pub(crate) use crate::volume::index::on_disk;

/// Whether `path` has the extended attribute `name` (never following a
/// symbolic link: tar archives the link itself).
fn has_attribute(path: &CString, name: &str) -> bool {
    let name = CString::new(name).expect("no NUL in an attribute name");
    // SAFETY: NUL-terminated strings; a null buffer of length 0 asks only
    // for the value's size.
    let rc = unsafe { nix::libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    rc >= 0
}

fn kind_of(ft: &std::fs::FileType) -> Option<Kind> {
    Some(if ft.is_dir() {
        Kind::Folder
    } else if ft.is_file() {
        Kind::File
    } else if ft.is_symlink() {
        Kind::Symlink
    } else if ft.is_fifo() {
        Kind::Fifo
    } else if ft.is_char_device() {
        Kind::CharDevice
    } else if ft.is_block_device() {
        Kind::BlockDevice
    } else {
        return None;
    })
}

/// Whether the snapshot's coarser kind admits what is on disk now.
fn kind_agrees(recorded: FileKind, now: Kind) -> bool {
    match recorded {
        FileKind::Dir => now == Kind::Folder,
        FileKind::Regular => now == Kind::File,
        FileKind::Symlink => now == Kind::Symlink,
        FileKind::Special => matches!(now, Kind::Fifo | Kind::CharDevice | Kind::BlockDevice),
    }
}

/// Step 3: the snapshot's entries, sorted bytewise by path, each looked at
/// on disk under `root`. The unit's dotfile is listed when it is on disk,
/// at the size it has now (it is not content, ADR-0012 2026-10-07 item 24),
/// and left out when it is not. Any other entry gone, or of another kind
/// than the snapshot recorded, is refused: the snapshot no longer describes
/// the unit. A socket is never listed (item 270; the snapshot leaves it
/// out).
pub(crate) fn scan(conn: &Connection, snapshot_id: i64, root: &Path, unit: &str) -> Result<Scan> {
    let started_ns = now_ns();
    let mut stmt = conn.prepare(&format!(
        "SELECT p.path, fv.kind, fv.size_bytes, fv.link_target FROM {} WHERE fv.snapshot_id = ?1",
        crate::db::files::VERSION_FILES
    ))?;
    let mut recorded: Vec<(String, FileKind, i64, Option<String>)> = stmt
        .query_map(params![snapshot_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, FileKind>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let dotfile = crate::unit::dotfile::UNIT_DOTFILE;
    if !recorded.iter().any(|(p, ..)| p == dotfile) {
        // Not content: listed at the size it has now.
        recorded.push((dotfile.to_string(), FileKind::Regular, 0, None));
    }
    recorded.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    recorded.dedup_by(|a, b| a.0 == b.0);

    let mut entries = Vec::with_capacity(recorded.len());
    for (i, (path, kind, recorded_size, recorded_target)) in recorded.into_iter().enumerate() {
        if i % 4096 == 0 {
            crate::signal::check(|| format!("stopped while looking at unit \"{unit}\"'s files"))?;
        }
        let is_dotfile = crate::unit::dotfile::is_unit_dotfile(&path);
        let full = root.join(on_disk(&path));
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && is_dotfile => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(TapectlError::Other(format!(
                    "source entry missing: {path} — unit \"{unit}\"'s snapshot lists it and it \
                     is gone from {}. Take a new snapshot (`tapectl snapshot create {unit}`) \
                     and stage that.",
                    root.display()
                )))
            }
            Err(e) => {
                return Err(TapectlError::Other(format!(
                    "cannot stat source entry: {path} ({e})"
                )))
            }
        };
        let now = kind_of(&meta.file_type());
        let Some(now) = now.filter(|k| (is_dotfile && *k == Kind::File) || kind_agrees(kind, *k))
        else {
            return Err(TapectlError::Other(format!(
                "DIRTY: source entry {path} of unit \"{unit}\" is no longer the kind of entry \
                 its snapshot recorded ({}). Take a new snapshot (`tapectl snapshot create \
                 {unit}`) and stage that.",
                kind.as_str()
            )));
        };
        // §3.2: the list is the snapshot's own entries by path, kind and
        // size. A file that is not the size the snapshot recorded was edited
        // since the source check: refused, not listed at its new size (#591
        // 1-2). The dotfile is not content and is listed as it is.
        if !is_dotfile && kind == FileKind::Regular && now == Kind::File {
            let on_disk_size = meta.len();
            if i64::try_from(on_disk_size).ok() != Some(recorded_size) {
                return Err(TapectlError::Other(format!(
                    "DIRTY: source file size changed: {path} (expected {recorded_size} bytes, \
                     found {on_disk_size} bytes) — it was edited between the source check and \
                     the scan of unit \"{unit}\". Take a new snapshot (`tapectl snapshot \
                     create {unit}`) and stage that instead."
                )));
            }
        }
        // A link that leads elsewhere is a change as an edited file is
        // (review 18 F2): archived in silence, two copies of one version
        // would differ. By its target alone; a version that recorded none (a
        // tape's old catalog) has nothing to compare.
        if let (Kind::Symlink, Some(was)) = (now, &recorded_target) {
            let leads = super::validate::link_target(&full).map_err(|e| {
                TapectlError::Other(format!("cannot read symlink target: {path} ({e})"))
            })?;
            if leads != *was {
                return Err(TapectlError::Other(format!(
                    "DIRTY: symbolic link changed since the snapshot: {path} leads to {leads}, \
                     and led to {was}. Take a new snapshot (`tapectl snapshot create {unit}`) \
                     and stage that instead."
                )));
            }
        }
        let c = CString::new(full.as_os_str().as_bytes())
            .map_err(|_| TapectlError::Other(format!("a source path holds a NUL byte: {path}")))?;
        let acl = AclOnDisk {
            access: has_attribute(&c, "system.posix_acl_access"),
            default: has_attribute(&c, "system.posix_acl_default"),
        };
        entries.push(Entry {
            listed: Listed {
                size: if now == Kind::File { meta.len() } else { 0 },
                linked: matches!(now, Kind::File | Kind::Symlink)
                    && std::os::unix::fs::MetadataExt::nlink(&meta) > 1,
                path,
                kind: now,
                acl,
            },
            seen: Seen::of(&meta),
        });
    }
    // ADR-0012 item 306: the list begins with the unit's own root, ahead of
    // the sorted entries (a name like `#x` sorts before `.`, and the root is
    // not sorted among them). tar is given `./.` and writes the root folder
    // as `././` with its own mode, owner, times, attributes and ACLs.
    entries.insert(0, root_entry(root, unit)?);
    Ok(Scan {
        entries,
        started_ns,
    })
}

/// The unit's root as the list's first entry: path `.`, a folder, looked at
/// on disk as every entry is. The root is not in the snapshot (its walk
/// begins below it), so it is never compared with a recorded kind; tapectl's
/// own writes into it (the dotfile) move its mtime, which the recheck, like
/// every folder's, does not compare.
fn root_entry(root: &Path, unit: &str) -> Result<Entry> {
    let meta = std::fs::metadata(root).map_err(|e| {
        TapectlError::Other(format!(
            "cannot stat the root of unit \"{unit}\": {} ({e})",
            root.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(TapectlError::Other(format!(
            "DIRTY: the root of unit \"{unit}\", {}, is no longer a folder. Take a new \
             snapshot (`tapectl snapshot create {unit}`) and stage that.",
            root.display()
        )));
    }
    let c = CString::new(root.as_os_str().as_bytes()).map_err(|_| {
        TapectlError::Other(format!(
            "a source path holds a NUL byte: {}",
            root.display()
        ))
    })?;
    Ok(Entry {
        listed: Listed {
            path: ".".to_string(),
            kind: Kind::Folder,
            size: 0,
            acl: AclOnDisk {
                access: has_attribute(&c, "system.posix_acl_access"),
                default: has_attribute(&c, "system.posix_acl_default"),
            },
            linked: false,
        },
        seen: Seen::of(&meta),
    })
}

/// Step 5: each entry against what [`scan`] saw before tar ran. A file,
/// link or node must have the device, inode, size, mtime and ctime it had;
/// a folder, its device and inode (its mtime moves when a name in it
/// changes, which is not a change to what was archived). A regular file
/// whose ctime lay within [`RACY_WINDOW_NS`] of the scan is hashed from disk
/// and must hash as the stream did. Whatever tar said, a file changed under
/// it refuses the staging (invariant 7).
pub(crate) fn recheck(
    root: &Path,
    scan: &Scan,
    stream_sha: &std::collections::HashMap<&str, [u8; 32]>,
) -> Result<()> {
    let total = scan.entries.len();
    for (done, entry) in scan.entries.iter().enumerate() {
        if done % 4096 == 0 {
            crate::signal::check(|| {
                format!("stopped while re-checking the source ({done} of {total} entries)")
            })?;
        }
        let path = entry.listed.path.as_str();
        let meta = std::fs::symlink_metadata(root.join(on_disk(path))).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                changed_while_staging(path, "it was removed while tar read the unit")
            } else {
                TapectlError::Other(format!("cannot stat source entry: {path} ({e})"))
            }
        })?;
        let now = Seen::of(&meta);
        let before = entry.seen;
        let same = if entry.listed.kind == Kind::Folder {
            now.dev == before.dev && now.ino == before.ino
        } else {
            now == before
        };
        if !same {
            return Err(changed_while_staging(path, "it changed while tar read it"));
        }
        if entry.listed.kind == Kind::File && before.ctime_ns >= scan.started_ns - RACY_WINDOW_NS {
            let (again, _) = hash_source_file(&root.join(on_disk(path)), path)?;
            let streamed = stream_sha
                .get(path)
                .map(|h| crate::db::files::sha256_to_hex(h));
            if streamed.as_deref() != Some(again.as_str()) {
                return Err(changed_while_staging(
                    path,
                    "it hashed differently on disk than in the stream",
                ));
            }
        }
    }
    Ok(())
}

/// What a staging's slices came to.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Totals {
    pub(crate) slices: u64,
    pub(crate) plain: i64,
    pub(crate) encrypted: i64,
}

/// What the stream reader sends a staging's encryption (#601), in the
/// stream's order.
pub(crate) enum ToSlice {
    /// Slice `n` begins; `continues` as the cutter says (D22).
    Begin { n: u64, continues: bool },
    /// The open slice's next bytes.
    Bytes(Shared),
    /// The open slice ends.
    End { n: u64 },
}

/// A slice the encryption has finished: its file being synced.
pub(crate) struct Done {
    n: u64,
    continues: bool,
    sealing: Sealing,
}

/// What the encryption sends back.
pub(crate) enum FromSlice {
    Done(Done),
    Failed(TapectlError),
    /// It panicked: the panic's own payload, for the reader to resume, so
    /// the stage panics with what the encryption said and not with the
    /// scope's generic message.
    Panicked(Box<dyn std::any::Any + Send>),
}

/// A staging's slices, encrypted: each slice's cut packed when the staging
/// is compressed and age-encrypted, as `files::SliceWriter` does, in the
/// stream's order. On a thread of its own ([`Route::spawn`]), or on the
/// reader's ([`Route::inline`], the serial baseline).
pub(crate) struct Encrypting {
    staging: StagingDir,
    base: String,
    recipients: Vec<String>,
    packing: Option<Packing>,
    open: Option<(u64, bool, SliceWriter)>,
}

impl Encrypting {
    pub(crate) fn new(
        staging: &StagingDir,
        base: &str,
        recipients: &[String],
        packing: Option<Packing>,
    ) -> Self {
        Encrypting {
            staging: staging.clone(),
            base: base.to_string(),
            recipients: recipients.to_vec(),
            packing,
            open: None,
        }
    }

    fn handle(&mut self, msg: ToSlice) -> Result<Option<Done>> {
        match msg {
            ToSlice::Begin { n, continues } => {
                super::files::injected_panic(n);
                let w = self
                    .staging
                    .create_slice(&self.base, n, &self.recipients, self.packing)?;
                self.open = Some((n, continues, w));
                Ok(None)
            }
            ToSlice::Bytes(block) => {
                let (_, _, w) = self.open.as_mut().expect("a slice is open");
                w.write_block(block)?;
                Ok(None)
            }
            ToSlice::End { n } => {
                let (open_n, continues, w) = self.open.take().expect("a slice is open");
                debug_assert_eq!(open_n, n);
                let sealing = w.finish_encrypting()?;
                Ok(Some(Done {
                    n,
                    continues,
                    sealing,
                }))
            }
        }
    }
}

/// How the reader reaches the encryption.
pub(crate) enum Route {
    /// On the reader's own thread: the serial baseline.
    Inline(Box<Encrypting>),
    /// On a thread of its own, the reader's results coming back in order.
    Thread {
        tx: Option<mpsc::Sender<ToSlice>>,
        rx: mpsc::Receiver<FromSlice>,
    },
}

impl Route {
    pub(crate) fn inline(e: Encrypting) -> Route {
        Route::Inline(Box::new(e))
    }

    /// Start the encryption on a thread of its own in `scope`, each slice's
    /// file written and synced on a thread of its own beside it (#601).
    pub(crate) fn spawn<'scope>(
        scope: &'scope std::thread::Scope<'scope, '_>,
        mut e: Encrypting,
    ) -> Result<Route> {
        e.staging = e.staging.threaded(Budget::new(CIPHER_BUDGET));
        let (tx, from_reader) = mpsc::channel::<ToSlice>();
        let (to_reader, rx) = mpsc::channel::<FromSlice>();
        let hooks = super::Carried::capture();
        let session = crate::progress::handle();
        std::thread::Builder::new()
            .name("tapectl-slice-enc".into())
            .spawn_scoped(scope, move || {
                hooks.install();
                let _session = session.enter();
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    for msg in from_reader {
                        match e.handle(msg) {
                            Ok(None) => {}
                            Ok(Some(done)) => {
                                if to_reader.send(FromSlice::Done(done)).is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                let _ = to_reader.send(FromSlice::Failed(err));
                                return;
                            }
                        }
                    }
                }));
                if let Err(payload) = ran {
                    // The open slice's file goes with `e`, as this thread
                    // ends; the reader resumes the panic.
                    let _ = to_reader.send(FromSlice::Panicked(payload));
                }
            })
            .map_err(TapectlError::Io)?;
        Ok(Route::Thread { tx: Some(tx), rx })
    }
}

/// What the member hasher is sent (#601), in the stream's order: a file's
/// data range, asked before any of its bytes, and the stream's blocks, the
/// very blocks the encryption is given.
pub(crate) enum ToHash {
    /// A file's data: the stream's bytes `[start, start + len)`.
    Range { start: u64, len: u64 },
    /// The stream's bytes from `start`.
    Block { start: u64, block: Shared },
}

/// What the member hasher made of the files' data: a digest each, in
/// member order; or its panic.
type HashEnd = std::result::Result<Vec<[u8; 32]>, Box<dyn std::any::Any + Send>>;

/// The member hasher (#601): each file's sha256 on a thread of its own, so
/// the reader keeps the parse, the checks, the cut, the rows and the id map
/// and hashes nothing. The reader's sink asks for each file's data range
/// ([`Sink::hash_later`]); the slices send it each block they send the
/// encryption (no copy); the digests come back once the stream is staged,
/// in member order, for `tar::stream::fill_hashes`.
pub(crate) struct MemberHashing<'scope> {
    tx: Option<mpsc::Sender<ToHash>>,
    handle: Option<std::thread::ScopedJoinHandle<'scope, HashEnd>>,
}

impl<'scope> MemberHashing<'scope> {
    pub(crate) fn spawn(scope: &'scope std::thread::Scope<'scope, '_>) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<ToHash>();
        let hooks = super::Carried::capture();
        let session = crate::progress::handle();
        let handle = std::thread::Builder::new()
            .name("tapectl-member-hash".into())
            .spawn_scoped(scope, move || {
                hooks.install();
                let _session = session.enter();
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hash_members(rx)))
            })
            .map_err(TapectlError::Io)?;
        Ok(MemberHashing {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    /// Where the slices send their blocks.
    pub(crate) fn sender(&self) -> mpsc::Sender<ToHash> {
        self.tx.clone().expect("held until the digests are taken")
    }

    /// Ask for a file's data range: false when the hasher has stopped.
    fn ask(&self, start: u64, len: u64) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(ToHash::Range { start, len }).is_ok())
    }

    /// The digests, in member order, once every other sender (the slices')
    /// is gone; the hasher's panic resumed here, with its own payload.
    pub(crate) fn digests(mut self) -> Vec<[u8; 32]> {
        drop(self.tx.take());
        let joined = self.handle.take().expect("joined once").join();
        match joined {
            Ok(Ok(digests)) => digests,
            Ok(Err(payload)) | Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

/// The member hasher's loop: each block hashed into the ranges it covers,
/// in order, and dropped (its budget's credit with it) before the next.
/// A range asked after its bytes passed, or a block out of the stream's
/// order, is a fault of the reader's, never a wrong digest: it panics.
fn hash_members(rx: mpsc::Receiver<ToHash>) -> Vec<[u8; 32]> {
    use sha2::Digest;

    let mut digests: Vec<[u8; 32]> = Vec::new();
    // Ranges asked and not yet whole: `[start, end)`.
    let mut ranges: VecDeque<(u64, u64)> = VecDeque::new();
    let mut hasher: Option<crate::pass_count::Sha256> = None;
    // The stream offset the blocks have reached.
    let mut reached = 0u64;
    #[cfg(test)]
    let mut asked = 0u64;
    for msg in rx {
        match msg {
            ToHash::Range { start, len } => {
                assert!(
                    start >= reached,
                    "a file's data range at {start} was asked after the blocks reached {reached}"
                );
                #[cfg(test)]
                {
                    asked += 1;
                    super::files::faults::member_hash(asked);
                }
                ranges.push_back((start, start + len));
            }
            ToHash::Block { start, block } => {
                assert_eq!(
                    start, reached,
                    "the blocks reach the hasher in stream order"
                );
                let end = start + block.bytes.len() as u64;
                while let Some(&(from, to)) = ranges.front() {
                    // A range past this block, or an empty one at its end
                    // that a later block's start will reach.
                    if from > end || (from == end && to > from) {
                        break;
                    }
                    let (a, b) = (from.max(start), to.min(end));
                    if b > a {
                        hasher
                            .get_or_insert_with(crate::pass_count::Sha256::new)
                            .update(&block.bytes[(a - start) as usize..(b - start) as usize]);
                    }
                    if to > end {
                        break;
                    }
                    let digest = hasher.take().unwrap_or_default().finalize().into();
                    digests.push(digest);
                    ranges.pop_front();
                }
                reached = end;
            }
        }
    }
    // Empty files after the last block's end.
    while let Some(&(from, to)) = ranges.front() {
        if from != to {
            break;
        }
        digests.push(crate::pass_count::Sha256::new().finalize().into());
        ranges.pop_front();
    }
    #[cfg(test)]
    super::files::faults::bend_digests(&mut digests);
    digests
}

/// How many slices may be in flight at once (#601): begun and not yet
/// recorded, whether still being encrypted, being written and synced, or
/// synced and waiting their turn. Each holds its file's writer thread and
/// that writer's hash, so this bounds a stage's threads whatever its slice
/// size (`staging::jobs::MEMORY_PER_JOB` counts them); before the reader
/// begins another slice it waits for the oldest to be recorded.
pub(crate) const SLICES_IN_FLIGHT: u64 = 8;

/// The cutter's slices, as staged files: the reader's side (#601). Each
/// slice's bytes go to [`Encrypting`] in blocks of `files::BLOCK_BYTES`,
/// holding at most `files::PLAIN_BUDGET` in flight; each finished slice is
/// recorded in `stage_slices`, in slice order, once its file is synced.
pub(crate) struct StagedSlices<'a> {
    conn: &'a Connection,
    stage_set_id: i64,
    packing: Option<Packing>,
    slice_size: u64,
    unit: &'a str,
    on_slice: &'a dyn Fn(u64),
    route: Route,
    budget: Budget,
    block: Option<Block>,
    /// Finished slices not yet recorded, oldest first.
    unrecorded: VecDeque<Done>,
    /// Slices ended (sent to the encryption) and recorded.
    ended: u64,
    /// Whether this staging has returned its error: the one that stands.
    spent: bool,
    /// The member hasher's feed, when the files are hashed on a thread of
    /// their own ([`MemberHashing`]): each block the encryption is sent.
    hash_tx: Option<mpsc::Sender<ToHash>>,
    /// The stream offset of the next byte written, and of the gathered
    /// block's first.
    pos: u64,
    block_start: u64,
    pub(crate) totals: Totals,
}

/// Why the encryption stopped short.
enum Stop {
    Failed(TapectlError),
    Panicked(Box<dyn std::any::Any + Send>),
}

impl Stop {
    /// The stage's error; a panic resumed here, with its own payload.
    fn into_error(self) -> TapectlError {
        match self {
            Stop::Failed(e) => e,
            Stop::Panicked(p) => std::panic::resume_unwind(p),
        }
    }
}

/// The encryption's thread is gone and said nothing.
fn went_quiet() -> TapectlError {
    TapectlError::Other(
        "the thread encrypting the slices stopped without saying why; nothing was staged".into(),
    )
}

impl<'a> StagedSlices<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        conn: &'a Connection,
        stage_set_id: i64,
        packing: Option<Packing>,
        slice_size: u64,
        unit: &'a str,
        on_slice: &'a dyn Fn(u64),
        route: Route,
    ) -> Self {
        StagedSlices {
            conn,
            stage_set_id,
            packing,
            slice_size,
            unit,
            on_slice,
            route,
            budget: Budget::new(PLAIN_BUDGET),
            block: None,
            unrecorded: VecDeque::new(),
            ended: 0,
            spent: false,
            hash_tx: None,
            pos: 0,
            block_start: 0,
            totals: Totals::default(),
        }
    }

    /// Send the member hasher every block the encryption is sent.
    pub(crate) fn feed_hasher(&mut self, tx: mpsc::Sender<ToHash>) {
        self.hash_tx = Some(tx);
    }

    /// Hand `msg` to the encryption, and record what has finished.
    fn send(&mut self, msg: ToSlice) -> Result<()> {
        match &mut self.route {
            Route::Inline(e) => {
                if let Some(done) = e.handle(msg)? {
                    self.unrecorded.push_back(done);
                }
            }
            Route::Thread { tx, .. } => {
                let sent = tx.as_ref().map(|tx| tx.send(msg).is_ok());
                if sent != Some(true) {
                    return Err(self.fail(Stop::Failed(went_quiet())));
                }
                self.hear(false)?;
            }
        }
        self.record_ready()
    }

    /// Take what the encryption has sent: every message waiting and, when
    /// `wait`, at least one. A failure or panic it reports ends the stage
    /// ([`StagedSlices::fail`]).
    fn hear(&mut self, mut wait: bool) -> Result<()> {
        loop {
            let Route::Thread { rx, .. } = &self.route else {
                return Ok(());
            };
            let msg = if wait {
                rx.recv().ok()
            } else {
                rx.try_recv().ok()
            };
            let msg = match msg {
                Some(msg) => msg,
                None if wait => return Err(self.fail(Stop::Failed(went_quiet()))),
                None => return Ok(()),
            };
            wait = false;
            match msg {
                FromSlice::Done(done) => self.unrecorded.push_back(done),
                FromSlice::Failed(e) => return Err(self.fail(Stop::Failed(e))),
                FromSlice::Panicked(p) => return Err(self.fail(Stop::Panicked(p))),
            }
        }
    }

    /// Send the gathered block on: to the encryption, and the same block
    /// to the member hasher.
    fn send_block(&mut self) -> Result<()> {
        match self.block.take() {
            Some(block) if !block.bytes.is_empty() => {
                let block = Arc::new(block);
                if let Some(tx) = &self.hash_tx {
                    let sent = tx.send(ToHash::Block {
                        start: self.block_start,
                        block: Arc::clone(&block),
                    });
                    if sent.is_err() {
                        // The hasher stopped: the reader's next file
                        // finds out why (`StageSink::hash_later`).
                        self.hash_tx = None;
                    }
                }
                self.send(ToSlice::Bytes(block))
            }
            _ => Ok(()),
        }
    }

    /// Record the oldest finished slices whose files are synced.
    fn record_ready(&mut self) -> Result<()> {
        while let Some(front) = self.unrecorded.front() {
            if !front.sealing.is_ready() {
                break;
            }
            let done = self.unrecorded.pop_front().expect("a front");
            self.record(done)?;
        }
        Ok(())
    }

    /// Before slice `n` begins: while [`SLICES_IN_FLIGHT`] slices are begun
    /// and not recorded, wait for the oldest and record it.
    fn room_for(&mut self, n: u64) -> Result<()> {
        while n - 1 - self.totals.slices >= SLICES_IN_FLIGHT {
            match self.unrecorded.pop_front() {
                Some(done) => self.record(done)?,
                // The oldest is still being encrypted.
                None if matches!(self.route, Route::Thread { .. }) => self.hear(true)?,
                // Inline, each slice is finished as it ends.
                None => {
                    return Err(TapectlError::Other(format!(
                        "unit \"{}\": slice {} was begun with slice {} unfinished",
                        self.unit,
                        n,
                        self.totals.slices + 1
                    )))
                }
            }
        }
        Ok(())
    }

    /// The stream has ended and the cutter closed its last slice: wait for
    /// every slice and record it. What the staging's slices came to.
    pub(crate) fn finish(mut self) -> Result<Totals> {
        let sent = self.send_block();
        self.spend(sent)?;
        if let Route::Thread { tx, .. } = &mut self.route {
            drop(tx.take());
        }
        while let Route::Thread { rx, .. } = &self.route {
            let Ok(msg) = rx.recv() else { break };
            match msg {
                FromSlice::Done(done) => self.unrecorded.push_back(done),
                FromSlice::Failed(e) => return Err(self.fail(Stop::Failed(e))),
                FromSlice::Panicked(p) => return Err(self.fail(Stop::Panicked(p))),
            }
        }
        while let Some(done) = self.unrecorded.pop_front() {
            self.record(done)?;
        }
        if self.totals.slices != self.ended {
            return Err(TapectlError::Other(format!(
                "unit \"{}\": slice {} was never staged: the thread encrypting the slices \
                 stopped. Nothing was staged.",
                self.unit,
                self.totals.slices + 1
            )));
        }
        Ok(self.totals)
    }

    /// The stage fails with `why`, unless an earlier slice failed first
    /// (#601): whichever failure the stage meets first in slice order is
    /// its error, as serially, where each slice is finished before the
    /// reader reads past it — not whichever thread noticed first. So the
    /// finished slices are settled in order first ([`Self::settle_all`]),
    /// then the encryption's own failure is preferred to the reader's.
    fn fail(&mut self, why: Stop) -> TapectlError {
        self.spent = true;
        match self.settle_all() {
            Some(earlier) => earlier.into_error(),
            None => why.into_error(),
        }
    }

    /// The reader is about to refuse the stream (or tar's exit, or the
    /// cutter's end): the failure of a slice before that point, which the
    /// stage met first, when there was one. `None` once this staging has
    /// already returned its own error: that one stands.
    pub(crate) fn earlier_failure(&mut self) -> Option<TapectlError> {
        if self.spent {
            return None;
        }
        self.spent = true;
        self.settle_all().map(Stop::into_error)
    }

    /// The stage is failing: stop the encryption, gather what it finished,
    /// and settle each finished slice in slice order without recording it
    /// (its file removed either way). The first slice's failure, else the
    /// encryption's own; `None` when nothing failed.
    fn settle_all(&mut self) -> Option<Stop> {
        let mut stop = None;
        if let Route::Thread { tx, rx } = &mut self.route {
            drop(tx.take());
            for msg in rx.iter() {
                let said = match msg {
                    FromSlice::Done(done) => {
                        self.unrecorded.push_back(done);
                        continue;
                    }
                    FromSlice::Failed(e) => Stop::Failed(e),
                    FromSlice::Panicked(p) => Stop::Panicked(p),
                };
                if stop.is_none() {
                    stop = Some(said);
                }
            }
        }
        while let Some(done) = self.unrecorded.pop_front() {
            match self.settle(done) {
                Ok((_, _, path, _)) => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => {
                    // The rest are dropped: each waits for its writer and
                    // removes its file.
                    self.unrecorded.clear();
                    return Some(Stop::Failed(e));
                }
            }
        }
        stop
    }

    /// `r`, marking this staging as having returned its error.
    fn spend<T>(&mut self, r: Result<T>) -> Result<T> {
        if r.is_err() {
            self.spent = true;
        }
        r
    }

    /// A finished slice, once its file is synced: dropped from the page
    /// cache and held to the packed bound. Its number, `continues`, path
    /// and sizes.
    fn settle(
        &mut self,
        done: Done,
    ) -> Result<(u64, bool, std::path::PathBuf, super::EncryptedSliceInfo)> {
        let Done {
            n,
            continues,
            sealing,
        } = done;
        let path = sealing.path().to_path_buf();
        let (info, file) = sealing.wait()?;
        // Issue #417: synced, so its pages are clean; the next read of
        // this slice is a tape write, possibly hours away, and a stage
        // writes a cartridge's worth of them through the page cache.
        crate::util::drop_cached(&file, &path);
        drop(file);
        if let (Some(p), Some(packed)) = (self.packing, info.packed_size) {
            let bound = packed_bound(self.slice_size);
            #[cfg(test)]
            let bound = bound_hook::get().unwrap_or(bound);
            if packed > bound {
                let _ = std::fs::remove_file(&path);
                return Err(TapectlError::Other(format!(
                    "slice {n} of unit \"{}\" packed with {} to {packed} bytes, past the bound \
                     the early warning's rules hold a slice to: slice_size ({} bytes) plus {}'s \
                     stated worst growth, {bound} bytes in all (volume-format-v3.md §3.4). A \
                     staging has one algorithm, so the slice is not stored unpacked in its \
                     place; nothing was staged.",
                    self.unit,
                    p.algorithm.name(),
                    self.slice_size,
                    p.algorithm.name(),
                )));
            }
        }
        Ok((n, continues, path, info))
    }

    /// A finished slice, settled ([`Self::settle`]) and recorded.
    fn record(&mut self, done: Done) -> Result<()> {
        let settled = self.settle(done);
        let (n, continues, path, info) = self.spend(settled)?;
        let recorded = super::record_encrypted_slice(
            self.conn,
            BusyPolicy::DEFAULT,
            self.stage_set_id,
            n as i64,
            continues,
            &path,
            &info,
        );
        self.spend(recorded)?;
        self.totals.slices = n;
        self.totals.plain += info.plain_size;
        self.totals.encrypted += info.encrypted_size;
        tracing::info!(
            slice = n,
            plain_mb = info.plain_size / (1024 * 1024),
            encrypted_mb = info.encrypted_size / (1024 * 1024),
            continues,
            "staged slice"
        );
        Ok(())
    }
}

impl Slices for StagedSlices<'_> {
    fn begin(&mut self, n: u64, continues: bool) -> Result<()> {
        let room = self.room_for(n);
        self.spend(room)?;
        (self.on_slice)(n);
        let sent = self.send(ToSlice::Begin { n, continues });
        self.spend(sent)
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.block.is_none() {
                self.block = Some(Block::new(Some(&self.budget)));
                self.block_start = self.pos;
            }
            let block = self.block.as_mut().expect("made above");
            let take = block.room().min(bytes.len());
            block.bytes.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            self.pos += take as u64;
            if block.room() == 0 {
                let sent = self.send_block();
                self.spend(sent)?;
            }
        }
        Ok(())
    }

    fn end(&mut self, n: u64) -> Result<()> {
        let sent = self.send_block();
        self.spend(sent)?;
        self.ended = n;
        let sent = self.send(ToSlice::End { n });
        self.spend(sent)
    }
}

/// The cutter holds the staging's slices by reference, so the reader keeps
/// them when the stream is refused ([`StagedSlices::earlier_failure`]).
impl Slices for &mut StagedSlices<'_> {
    fn begin(&mut self, n: u64, continues: bool) -> Result<()> {
        <StagedSlices as Slices>::begin(self, n, continues)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        <StagedSlices as Slices>::write(self, bytes)
    }

    fn end(&mut self, n: u64) -> Result<()> {
        <StagedSlices as Slices>::end(self, n)
    }
}

/// The stream reader's sink: the cutter, the rows, progress, and the
/// member hasher when the files are hashed on a thread of their own.
pub(crate) struct StageSink<'h, S> {
    pub(crate) cutter: Cutter<S>,
    pub(crate) rows: Vec<Row>,
    pub(crate) hashing: Option<MemberHashing<'h>>,
}

impl<S: Slices> Sink for StageSink<'_, S> {
    fn hash_later(&mut self, start: u64, len: u64) -> Result<bool> {
        let Some(hashing) = &self.hashing else {
            return Ok(false);
        };
        if hashing.ask(start, len) {
            return Ok(true);
        }
        // The hasher stopped: its panic is the stage's, here.
        let hashing = self.hashing.take().expect("held above");
        let _ = hashing.digests();
        Err(TapectlError::Other(
            "the thread hashing the files stopped without saying why; nothing was staged".into(),
        ))
    }

    fn member(&mut self, _start: u64, len: u64) -> Result<u64> {
        self.cutter.place(len)
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.cutter.bytes(bytes)?;
        crate::progress::add_bytes(bytes.len() as u64);
        Ok(())
    }

    fn row(&mut self, row: Row) -> Result<()> {
        #[cfg(test)]
        row_hook::fire(&row.path);
        self.rows.push(row);
        Ok(())
    }

    fn tail(&mut self, _start: u64, len: u64) -> Result<()> {
        self.cutter.place(len).map(|_| ())
    }
}

/// Test-only: hold the packed-slice bound to a figure a test chooses, on
/// this thread, so its refusal can be reached (the format's worst growth is
/// far above what any real frame adds).
#[cfg(test)]
pub(crate) mod bound_hook {
    use std::cell::Cell;

    thread_local! {
        static BOUND: Cell<Option<u64>> = const { Cell::new(None) };
    }

    pub(crate) fn set(bound: Option<u64>) {
        BOUND.with(|b| b.set(bound));
    }

    pub(super) fn get() -> Option<u64> {
        BOUND.with(|b| b.get())
    }
}

/// Test-only: run a closure once the stream reader has checked the member
/// of a given path, on this thread: how a test changes the source while tar
/// reads it, at a known place and not by a race.
#[cfg(test)]
pub(crate) mod row_hook {
    use std::cell::RefCell;

    type Hook = (String, Box<dyn FnOnce()>);

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `hook` once the member of `path` has passed.
    pub(crate) fn on(path: &str, hook: impl FnOnce() + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some((path.to_string(), Box::new(hook))));
    }

    pub(super) fn fire(path: &str) {
        let hook = HOOK.with(|h| {
            let mut h = h.borrow_mut();
            match h.take() {
                Some((p, f)) if p == path => Some(f),
                other => {
                    *h = other;
                    None
                }
            }
        });
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// #601: a stage's slices encrypted and written on threads of their own
/// hold every byte ADR-0012 item 333 names to what the serial staging
/// writes, end to end through `stage_create`; a failure at any slice ends
/// the stage as it did, and leaves nothing behind.
#[cfg(test)]
mod parallel_tests {
    use std::fs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::Duration;

    use rusqlite::{params, Connection};
    use sha2::Digest;
    use tempfile::TempDir;

    use super::super::files::faults::{self, Faults, Hold};
    use super::super::tests::{restage, setup_unit_with_excludes};
    use super::super::*;
    use super::{bound_hook, row_hook, Cutter, Slices, StageSink, SLICES_IN_FLIGHT};
    use crate::idmap::IdRow;
    use crate::volume::filetable::Row;

    /// The slice size of these tests: 64 KiB.
    const S: usize = 64 * 1024;

    fn sha_hex(b: &[u8]) -> String {
        format!("{:x}", sha2::Sha256::digest(b))
    }

    fn mixed_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        let mut v = Vec::with_capacity(n);
        while v.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if x.is_multiple_of(4) {
                v.extend_from_slice(b"some words that repeat, ");
            } else {
                v.push(x as u8);
            }
        }
        v.truncate(n);
        v
    }

    /// A whole-second mtime: GNU tar writes no extended header for a short
    /// name, so a file of `S - 512` bytes is a member of exactly `S`.
    fn whole_second_mtime(p: &Path) {
        let f = fs::File::options().write(true).open(p).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
    }

    /// The matrix's tree: small members across several slices, a member of
    /// exactly `slice_size`, a member larger than it (a run of three slices,
    /// the last partial), a hard-link pair, an empty file, a folder, and a
    /// late file after them all.
    fn tree(src: &Path) {
        for (i, len) in [3000usize, 7000, 20_000, 40_000, 9000].iter().enumerate() {
            fs::write(
                src.join(format!("a{i}.txt")),
                mixed_bytes(*len, i as u64 + 1),
            )
            .unwrap();
        }
        let exact = src.join("b-exact.bin");
        fs::write(&exact, mixed_bytes(S - 512, 7)).unwrap();
        whole_second_mtime(&exact);
        fs::write(src.join("c-run.bin"), mixed_bytes(2 * S + S / 2, 8)).unwrap();
        fs::write(src.join("d-linked.bin"), mixed_bytes(30_000, 9)).unwrap();
        fs::hard_link(src.join("d-linked.bin"), src.join("e-link.bin")).unwrap();
        fs::write(src.join("f-empty"), b"").unwrap();
        fs::create_dir_all(src.join("g")).unwrap();
        fs::write(src.join("g/inner.txt"), mixed_bytes(12_000, 10)).unwrap();
        fs::write(src.join("z-late.bin"), mixed_bytes(50_000, 11)).unwrap();
    }

    /// One slice, as item 333 holds it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Slice {
        number: i64,
        continues: bool,
        size: i64,
        sha_plain: String,
        /// The age payload: the cut, or the packed frame.
        payload: Vec<u8>,
        /// `encrypted_bytes` less the age header: a function of the payload.
        payload_len: i64,
    }

    /// A staging, as item 333 holds it. The ciphertext's size and hash are
    /// not in it: age draws a fresh key, nonce and grease stanza for every
    /// file (#489), so they differ between two serial stagings; each is
    /// checked against its own file instead.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Staging {
        stream_bytes: i64,
        num_slices: i64,
        compression: String,
        level: Option<i64>,
        slices: Vec<Slice>,
        files: Vec<Row>,
        ids: Vec<IdRow>,
    }

    fn identities(
        conn: &Connection,
        paths: &TapectlPaths,
    ) -> Vec<crate::crypto::identity::AnyIdentity> {
        let ids = crate::crypto::keys::load_tenant_identities(conn, &paths.keys_dir, "alice")
            .unwrap()
            .identities;
        assert!(!ids.is_empty(), "alice has keys");
        ids
    }

    fn decrypt(ids: &[crate::crypto::identity::AnyIdentity], bytes: &[u8]) -> Vec<u8> {
        let d = age::Decryptor::new(bytes).unwrap();
        let mut r = d
            .decrypt(ids.iter().map(|i| i as &dyn age::Identity))
            .unwrap();
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        out
    }

    /// The length of an age file's header: through the `---` MAC line.
    fn age_header_len(bytes: &[u8]) -> usize {
        let at = bytes
            .windows(5)
            .position(|w| w == b"\n--- ")
            .expect("an age header ends with its MAC line");
        at + 1 + bytes[at + 1..].iter().position(|b| *b == b'\n').unwrap() + 1
    }

    /// The cut a payload decodes to under `compression`.
    fn cut_of(compression: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        match compression {
            "none" => out.extend_from_slice(payload),
            "gzip" => {
                flate2::read::GzDecoder::new(payload)
                    .read_to_end(&mut out)
                    .unwrap();
            }
            "xz" => {
                liblzma::read::XzDecoder::new(payload)
                    .read_to_end(&mut out)
                    .unwrap();
            }
            "zstd" => out = zstd::decode_all(payload).unwrap(),
            other => panic!("{other}"),
        }
        out
    }

    /// Stage set `id` as item 333 holds it, after checking what is not
    /// held across stagings against its own files: each slice file's length
    /// and sha256 are its row's, its payload length is the age framing of
    /// its payload, and its cut is its row's size and sha256.
    fn capture(conn: &Connection, paths: &TapectlPaths, id: i64) -> Staging {
        let ids = identities(conn, paths);
        let (stream_bytes, num_slices, compression, level, total_encrypted): (
            i64,
            i64,
            String,
            Option<i64>,
            i64,
        ) = conn
            .query_row(
                "SELECT stream_bytes, num_slices, compression, compression_level,
                        total_encrypted_size
                 FROM stage_sets WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        let rows: Vec<(i64, bool, i64, String, i64, String, String)> = conn
            .prepare(
                "SELECT slice_number, continues, size_bytes, sha256_plain, encrypted_bytes,
                        sha256_encrypted, staging_path
                 FROM stage_slices WHERE stage_set_id = ?1 ORDER BY slice_number",
            )
            .unwrap()
            .query_map(params![id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let mut slices = Vec::new();
        let mut encrypted_sum = 0;
        let mut joined = 0usize;
        for (number, continues, size, sha_plain, encrypted, sha_encrypted, path) in rows {
            let bytes = fs::read(&path).unwrap();
            assert_eq!(
                bytes.len() as i64,
                encrypted,
                "slice {number}'s file length"
            );
            assert_eq!(sha_hex(&bytes), sha_encrypted, "slice {number}'s file hash");
            encrypted_sum += encrypted;
            let payload = decrypt(&ids, &bytes);
            let payload_len = encrypted - age_header_len(&bytes) as i64;
            let l = payload.len() as u64;
            assert_eq!(
                payload_len as u64,
                16 + l + 16 * l.div_ceil(65_536).max(1),
                "slice {number}: the payload is age's framing of its {l} bytes"
            );
            let cut = cut_of(&compression, &payload);
            assert_eq!(cut.len() as i64, size, "slice {number}'s cut length");
            assert_eq!(sha_hex(&cut), sha_plain, "slice {number}'s cut hash");
            joined += cut.len();
            slices.push(Slice {
                number,
                continues,
                size,
                sha_plain,
                payload,
                payload_len,
            });
        }
        assert_eq!(encrypted_sum, total_encrypted, "the set's encrypted total");
        assert_eq!(
            joined as i64, stream_bytes,
            "the cuts joined are the stream"
        );
        Staging {
            stream_bytes,
            num_slices,
            compression,
            level,
            slices,
            files: crate::db::stage_files::load(conn, id).unwrap(),
            ids: crate::db::stage_ids::load(conn, id).unwrap(),
        }
    }

    /// Stage `snap` again, serially or on the staging's threads.
    fn stage_again(
        conn: &Connection,
        paths: &TapectlPaths,
        config: &Config,
        snap: i64,
        serial: bool,
    ) -> i64 {
        serial_hook::set(serial);
        let id = restage(conn, paths, config, snap);
        serial_hook::set(false);
        id.unwrap()
    }

    /// The matrix's case: the tree at 64 KiB slices, compressed with
    /// `compression`, staged serially twice and on threads once.
    fn serial_equals_parallel(compression: &str, level: Option<i64>) {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        config.defaults.compression = compression.to_string();
        config.defaults.compression_level = level;
        tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();

        let serial = stage_again(&conn, &paths, &config, snap, true);
        let serial_again = stage_again(&conn, &paths, &config, snap, true);
        let parallel = stage_again(&conn, &paths, &config, snap, false);
        let serial = capture(&conn, &paths, serial);
        let serial_again = capture(&conn, &paths, serial_again);
        let parallel = capture(&conn, &paths, parallel);

        // The case is what it says.
        assert!(serial.slices.len() >= 6, "{} slices", serial.slices.len());
        assert!(
            serial.slices.iter().filter(|s| s.continues).count() >= 2,
            "a member larger than slice_size is a run of three slices"
        );
        assert!(
            serial.files.iter().any(|r| r.link.is_some()),
            "the hard link is a link member"
        );
        assert!(
            serial
                .files
                .iter()
                .any(|r| r.path == "b-exact.bin" && r.len() == S as u64),
            "a member of exactly slice_size"
        );
        // Positive control: two serial stagings of one snapshot agree, so
        // the comparison below is of the threads and nothing else.
        assert_eq!(serial, serial_again, "{compression}: serial against serial");
        assert_eq!(serial, parallel, "{compression}: serial against parallel");
    }

    #[test]
    fn parallel_staging_is_byte_for_byte_the_serial_one_uncompressed() {
        serial_equals_parallel("none", None);
    }

    #[test]
    fn parallel_staging_is_byte_for_byte_the_serial_one_gzip() {
        serial_equals_parallel("gzip", Some(1));
    }

    #[test]
    fn parallel_staging_is_byte_for_byte_the_serial_one_xz() {
        serial_equals_parallel("xz", Some(0));
    }

    #[test]
    fn parallel_staging_is_byte_for_byte_the_serial_one_zstd() {
        serial_equals_parallel("zstd", None);
    }

    /// The multi-block cases' slice size: 3 MiB, so a slice carries several
    /// of the reader's 1 MiB blocks and a partial last one.
    const BIG: usize = 3 << 20;

    /// The multi-block tree: a small file, a member of 7 MiB (a run of three
    /// slices, whose blocks cross the slices' ends), one of 2.5 MiB, and a
    /// small file after them.
    fn big_tree(src: &Path) {
        fs::write(src.join("a-small.txt"), mixed_bytes(5000, 21)).unwrap();
        fs::write(src.join("b-seven.bin"), mixed_bytes(7 << 20, 22)).unwrap();
        fs::write(src.join("c-two-half.bin"), mixed_bytes(5 << 19, 23)).unwrap();
        fs::write(src.join("d-small.txt"), mixed_bytes(9000, 24)).unwrap();
    }

    /// What one slice of the tests' cutter holds: its number, `continues`
    /// and its cut.
    #[derive(Default)]
    struct Mem {
        slices: Vec<(u64, bool, Vec<u8>)>,
    }

    impl Slices for Mem {
        fn begin(&mut self, n: u64, continues: bool) -> crate::error::Result<()> {
            self.slices.push((n, continues, Vec::new()));
            Ok(())
        }

        fn write(&mut self, bytes: &[u8]) -> crate::error::Result<()> {
            self.slices.last_mut().unwrap().2.extend_from_slice(bytes);
            Ok(())
        }

        fn end(&mut self, _n: u64) -> crate::error::Result<()> {
            Ok(())
        }
    }

    /// Review 18 F2: a link that leads elsewhere than at the snapshot is an
    /// edit, refused by the scan as an edited file is, and a change to
    /// whoever only advises a new staging. Its target alone counts: a link
    /// made again to the same place, one whose target is not UTF-8, and one
    /// no target is recorded of are all as they were.
    #[test]
    fn a_link_that_leads_elsewhere_since_the_snapshot_is_dirty() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let (conn, _paths, config, src) = setup_unit_with_excludes(&tmp, vec![]);
        let link = |name: &str, target: &[u8]| {
            let at = src.join(name);
            let _ = std::fs::remove_file(&at);
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at).unwrap();
        };
        link("current", b"2026-11");
        link("odd", b"\xfe\xfdtarget");
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let refused = || {
            let scan = super::scan(&conn, snap, &src, "unit1");
            let change =
                crate::staging::validate::first_change(&conn, snap, src.to_str().unwrap()).unwrap();
            assert_eq!(scan.is_err(), change.is_some(), "{change:?}");
            scan.err().map(|e| (e.to_string(), change.unwrap()))
        };
        assert_eq!(refused(), None, "as they were");
        link("current", b"2026-11");
        assert_eq!(refused(), None, "made again, to the same place");

        link("current", b"2026-12");
        let (said, change) = refused().expect("moved");
        assert!(
            said.starts_with("DIRTY: symbolic link changed since the snapshot: current leads to 2026-12, and led to 2026-11"),
            "{said}"
        );
        assert_eq!(change, "current is not a link to where it led");
        conn.execute("UPDATE file_versions SET link_target = NULL", [])
            .unwrap();
        assert_eq!(refused(), None, "nothing recorded to compare with");
        link("current", b"2026-11");
        link("odd", b"\xfe\xfctarget");
        assert_eq!(refused(), None);
        conn.execute(
            "UPDATE file_versions SET link_target = '\\xfe\\xfdtarget' WHERE path_id =
                    (SELECT id FROM paths WHERE path = 'odd')",
            [],
        )
        .unwrap();
        assert!(refused()
            .unwrap()
            .0
            .contains("odd leads to \\xfe\\xfctarget"));
    }

    /// The writes the oracle feeds a packer, in turn: none of them the
    /// staging's 1 MiB block.
    const IRREGULAR: [usize; 4] = [1, 7777, 64 * 1024, (1 << 20) + 3];

    /// The oracle, independent of #601's code: `staged`'s stream (its cuts
    /// joined, each held to its row's hash by `capture`) read again by the
    /// stream reader and cut by the cutter into memory, each cut packed by a
    /// fresh `pack::Packer` fed in [`IRREGULAR`] writes. Each slice's
    /// `continues`, cut and frame must be what the staging wrote: the frames
    /// do not depend on how their cut is blocked, so they are what the
    /// serial staging before #601 wrote (677a9b10's packer is this one).
    fn oracle_agrees(conn: &Connection, config: &Config, snap: i64, src: &Path, staged: &Staging) {
        let stream: Vec<u8> = staged
            .slices
            .iter()
            .flat_map(|s| cut_of(&staged.compression, &s.payload))
            .collect();
        assert_eq!(stream.len() as i64, staged.stream_bytes);
        let scan = super::scan(conn, snap, src, "unit1").unwrap();
        // The reader's own hash: the file table's, made by the member
        // hasher, is held to it below.
        let mut sink = StageSink {
            cutter: Cutter::new(BIG as u64, Mem::default()).unwrap(),
            rows: Vec::new(),
            hashing: None,
        };
        crate::tar::read_stream(
            stream.as_slice(),
            scan.entries.iter().map(|e| e.listed.clone()),
            crate::tar::Rules {
                acls: config.defaults.preserve_acls,
            },
            crate::idmap::Collector::new(),
            &mut sink,
        )
        .unwrap();
        // The stream joined from the staging's cuts holds tar's members as
        // the reader saw them on tar's own pipe, upstream of #601's blocks:
        // each member's row (its hash among the rest) is the file table's.
        assert_eq!(sink.rows, staged.files, "the joined cuts are tar's stream");
        let (made, mem) = sink.cutter.finish().unwrap();
        assert_eq!(made as usize, staged.slices.len());
        assert_eq!(mem.slices.len(), staged.slices.len());
        let packing = super::super::pack::packing(&staged.compression, staged.level).unwrap();
        let mut fed_every_size = false;
        for ((n, continues, cut), slice) in mem.slices.iter().zip(&staged.slices) {
            assert_eq!(*n as i64, slice.number);
            assert_eq!(*continues, slice.continues, "slice {n}'s continues");
            assert_eq!(sha_hex(cut), slice.sha_plain, "slice {n}'s cut");
            let Some(p) = packing else {
                assert_eq!(*cut, slice.payload, "slice {n}: the payload is the cut");
                continue;
            };
            let mut packer = super::super::pack::Packer::new(p, Vec::new()).unwrap();
            let mut rest = cut.as_slice();
            for size in IRREGULAR.iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let k = (*size).min(rest.len());
                fed_every_size |= k == IRREGULAR[3];
                std::io::Write::write_all(&mut packer, &rest[..k]).unwrap();
                rest = &rest[k..];
            }
            let (frame, packed) = packer.finish().unwrap();
            assert_eq!(packed, frame.len() as u64);
            assert!(
                frame == slice.payload,
                "slice {n}: the staged frame ({} bytes) is not the packer's ({} bytes) fed \
                 in irregular writes",
                slice.payload.len(),
                frame.len()
            );
        }
        assert!(
            packing.is_none() || fed_every_size,
            "a write of 1 MiB + 3 was fed"
        );
    }

    /// The multi-block case: the big tree at 3 MiB slices, compressed with
    /// `compression`, staged serially and on threads; equal, and both what
    /// the oracle makes of the stream.
    fn big_serial_equals_parallel(compression: &str, level: Option<i64>) {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = BIG.to_string();
        config.defaults.compression = compression.to_string();
        config.defaults.compression_level = level;
        big_tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let serial = stage_again(&conn, &paths, &config, snap, true);
        let parallel = stage_again(&conn, &paths, &config, snap, false);
        let serial = capture(&conn, &paths, serial);
        let parallel = capture(&conn, &paths, parallel);

        // The case is what it says: slices of several blocks, a partial
        // last block, and a member run across slices.
        let block = 1i64 << 20;
        assert!(serial.slices.len() >= 4, "{} slices", serial.slices.len());
        assert!(
            serial.slices.iter().filter(|s| s.size > 2 * block).count() >= 3,
            "slices of several blocks"
        );
        assert!(
            serial.slices.iter().any(|s| s.size % block != 0),
            "a partial last block"
        );
        assert!(
            serial.slices.iter().filter(|s| s.continues).count() >= 2,
            "the 7 MiB member runs across three slices"
        );
        assert_eq!(serial, parallel, "{compression}: serial against parallel");
        oracle_agrees(&conn, &config, snap, &src, &parallel);
    }

    #[test]
    fn several_blocks_a_slice_stage_byte_for_byte_uncompressed() {
        big_serial_equals_parallel("none", None);
    }

    #[test]
    fn several_blocks_a_slice_stage_byte_for_byte_gzip() {
        big_serial_equals_parallel("gzip", Some(1));
    }

    #[test]
    fn several_blocks_a_slice_stage_byte_for_byte_xz() {
        big_serial_equals_parallel("xz", Some(0));
    }

    #[test]
    fn several_blocks_a_slice_stage_byte_for_byte_zstd() {
        big_serial_equals_parallel("zstd", None);
    }

    /// The oracle's own control: it tells a frame one byte apart, and a
    /// `continues` flipped.
    #[test]
    fn the_oracle_tells_a_different_frame_apart() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = BIG.to_string();
        config.defaults.compression = "zstd".to_string();
        big_tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let staged = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &config, snap, false),
        );
        oracle_agrees(&conn, &config, snap, &src, &staged);
        let mut flipped = staged.clone();
        flipped.slices[1].continues ^= true;
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            oracle_agrees(&conn, &config, snap, &src, &flipped)
        }));
        assert!(caught.is_err(), "a flipped continues is told apart");
        // A frame of the same cut, packed at another level: it decodes the
        // same and is another frame.
        let mut other = staged.clone();
        let cut = cut_of("zstd", &other.slices[0].payload);
        other.slices[0].payload = zstd::encode_all(cut.as_slice(), 19).unwrap();
        assert_ne!(other.slices[0].payload, staged.slices[0].payload);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            oracle_agrees(&conn, &config, snap, &src, &other)
        }));
        assert!(
            caught.is_err(),
            "another frame of the same cut is told apart"
        );
    }

    /// The oracle's tie to tar's own stream: uncompressed, a byte of the
    /// 7 MiB member flipped in the middle of its largest slice, that cut's
    /// hash made to agree, is told apart by the member's row alone.
    #[test]
    fn the_oracle_tells_a_member_byte_apart_from_tars_stream() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = BIG.to_string();
        big_tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let staged = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &config, snap, false),
        );
        oracle_agrees(&conn, &config, snap, &src, &staged);
        let mut bent = staged.clone();
        let big = (0..bent.slices.len())
            .max_by_key(|i| bent.slices[*i].payload.len())
            .unwrap();
        let slice = &mut bent.slices[big];
        assert!(slice.payload.len() > 2 << 20, "a slice of the 7 MiB member");
        let middle = slice.payload.len() / 2;
        slice.payload[middle] ^= 1;
        slice.sha_plain = sha_hex(&slice.payload);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            oracle_agrees(&conn, &config, snap, &src, &bent)
        }));
        let said = caught
            .err()
            .and_then(|p| p.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(said.contains("the joined cuts are tar's stream"), "{said}");
    }

    /// A unit of one slice: the root, one small file and the tail.
    #[test]
    fn a_unit_of_one_slice_stages_the_same_on_threads() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, config, src) = setup_unit_with_excludes(&tmp, vec![]);
        fs::write(src.join("only.txt"), b"one small file").unwrap();
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let serial = stage_again(&conn, &paths, &config, snap, true);
        let parallel = stage_again(&conn, &paths, &config, snap, false);
        let serial = capture(&conn, &paths, serial);
        assert_eq!(serial.num_slices, 1);
        assert_eq!(serial, capture(&conn, &paths, parallel));
    }

    /// The comparison's negative control: it tells a different staging
    /// apart, by its cut and by one byte of one payload.
    #[test]
    fn the_comparison_tells_a_different_staging_apart() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let a = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &config, snap, false),
        );
        let mut wider = config.clone();
        wider.defaults.slice_size = (2 * S).to_string();
        let b = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &wider, snap, false),
        );
        assert_ne!(a, b, "another slice size is another staging");
        let mut c = a.clone();
        c.slices[1].payload[100] ^= 1;
        assert_ne!(a, c, "one payload byte apart");
    }

    /// The staging's paths in a stage's outcome, as `ORDER BY slice_number`.
    fn slice_paths(conn: &Connection, id: i64) -> Vec<PathBuf> {
        conn.prepare(
            "SELECT staging_path FROM stage_slices WHERE stage_set_id = ?1
             ORDER BY slice_number",
        )
        .unwrap()
        .query_map(params![id], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| PathBuf::from(p.unwrap()))
        .collect()
    }

    /// Slices that finish out of order are recorded in order, each after
    /// its sync (#409). The first slice's sync is held until the second's
    /// is done, so the second finishes first, by a handshake and not a
    /// sleep; the log of syncs, kept on the files' writer threads, reaches
    /// this thread (the hook carried, its positive control); the bytes are
    /// the serial staging's still.
    #[test]
    fn slices_finished_out_of_order_are_recorded_in_order() {
        use super::super::durability::{self, Event};

        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let serial = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &config, snap, true),
        );

        let _ = durability::take();
        let _ = durability::take_synced_on();
        let seals = std::sync::Arc::default();
        faults::set(Faults {
            hold_seal: Some(Hold {
                held: 1,
                until: 2,
                limit: Duration::from_secs(120),
            }),
            seals: std::sync::Arc::clone(&seals),
            ..Faults::default()
        });
        let id = stage_again(&conn, &paths, &config, snap, false);
        faults::set(Faults::default());
        assert!(!seals.0.lock().unwrap().timed_out, "slice 2 synced first");
        let log = durability::take();
        let synced_on = durability::take_synced_on();

        let ages = slice_paths(&conn, id);
        assert!(ages.len() >= 3, "{} slices", ages.len());
        let at = |e: &Event| {
            log.iter()
                .position(|x| x == e)
                .unwrap_or_else(|| panic!("{e:?} is not in the durability log: {log:?}"))
        };
        assert!(
            at(&Event::Synced(ages[1].clone())) < at(&Event::Synced(ages[0].clone())),
            "positive control: slice 2 was synced before slice 1: {log:?}"
        );
        let recorded: Vec<usize> = ages
            .iter()
            .map(|p| at(&Event::Recorded(p.clone())))
            .collect();
        assert!(
            recorded.windows(2).all(|w| w[0] < w[1]),
            "recorded in slice order: {log:?}"
        );
        for age in &ages {
            assert!(at(&Event::Synced(age.clone())) < at(&Event::Recorded(age.clone())));
        }
        for age in &ages {
            let (_, name) = synced_on
                .iter()
                .find(|(p, _)| p == age)
                .unwrap_or_else(|| panic!("{} was synced: {synced_on:?}", age.display()));
            assert!(
                name.as_deref()
                    .is_some_and(|n| n.starts_with("tapectl-slice-file-")),
                "{} was synced on its file's writer thread, not {name:?}",
                age.display()
            );
        }
        assert_eq!(serial, capture(&conn, &paths, id));
    }

    /// A stage holding slice 1's seal until slice `until` has synced, at
    /// 64 KiB slices: whether the hold gave up waiting.
    fn held_until(until: u64, limit: Duration) -> bool {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        tree(&src);
        fs::write(src.join("y-big.bin"), mixed_bytes(1 << 20, 12)).unwrap();
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let seals = std::sync::Arc::default();
        faults::set(Faults {
            hold_seal: Some(Hold {
                held: 1,
                until,
                limit,
            }),
            seals: std::sync::Arc::clone(&seals),
            ..Faults::default()
        });
        let id = stage_again(&conn, &paths, &config, snap, false);
        faults::set(Faults::default());
        assert!(slice_paths(&conn, id).len() as u64 > SLICES_IN_FLIGHT + 1);
        let timed_out = seals.0.lock().unwrap().timed_out;
        timed_out
    }

    /// At most [`SLICES_IN_FLIGHT`] slices are begun and not recorded,
    /// whatever the slice size: with slice 1 unrecorded, slices 2 to 8 are
    /// begun and synced (so slice 1's hold, waiting for slice 8, is let
    /// go), and slice 9 is not begun at all (so a hold waiting for it gives
    /// up). The bound is the stage's threads' (`staging::jobs`).
    #[test]
    fn no_more_than_eight_slices_are_in_flight() {
        assert_eq!(SLICES_IN_FLIGHT, 8);
        assert!(
            !held_until(SLICES_IN_FLIGHT, Duration::from_secs(120)),
            "slices 2 to 8 begin while slice 1 is unrecorded"
        );
        assert!(
            held_until(SLICES_IN_FLIGHT + 1, Duration::from_secs(3)),
            "slice 9 waits for slice 1"
        );
    }

    /// The serial seam's own control: serially, every sync runs on the
    /// calling thread.
    #[test]
    fn a_serial_stage_syncs_on_the_calling_thread() {
        use super::super::durability;

        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let _ = durability::take_synced_on();
        stage_again(&conn, &paths, &config, snap, true);
        let me = std::thread::current().name().map(str::to_string);
        let synced_on = durability::take_synced_on();
        assert!(synced_on.len() >= 6, "{synced_on:?}");
        assert!(synced_on.iter().all(|(_, n)| *n == me), "{synced_on:?}");
    }

    /// How a stage that failed ended: its error (the stage set's name made
    /// generic), whether it panicked, its set's status and tar's report's
    /// outcome, the `.age` files left in staging with no row, and the set's
    /// rows.
    #[derive(Debug)]
    struct Failed {
        error: String,
        panicked: bool,
        status: Option<String>,
        tar_outcome: Option<String>,
        /// Budgets made by the stage, and those still lending a credit.
        budgets: (usize, usize),
        unrecorded: Vec<String>,
        recorded_rows: i64,
        /// [`faults::at_refusal`]: the member hasher's ranges taken, and
        /// its hold ended, when the reader's refusal reached the stage.
        at_refusal: Option<(u64, bool)>,
        /// [`faults::hash_hold_ran_out`]: the member hasher's hold ended
        /// at its cap, not on its condition.
        hash_hold_ran_out: bool,
        /// [`faults::refusal_wait_ran_out`]: the refusal gave up waiting
        /// for the member hasher to reach its hold.
        refusal_wait_ran_out: bool,
    }

    /// The outcome tar's report records for stage set `id`.
    fn tar_outcome(conn: &Connection, id: i64) -> Option<String> {
        conn.query_row(
            "SELECT outcome FROM tar_create_reports WHERE stage_set_id = ?1
             ORDER BY id DESC LIMIT 1",
            params![id],
            |r| r.get(0),
        )
        .ok()
    }

    /// Stage `snap` once more with `arm` run first, serially or on threads,
    /// and say how it ended.
    fn fail_once(
        conn: &Connection,
        paths: &TapectlPaths,
        config: &Config,
        snap: i64,
        src: &Path,
        serial: bool,
        arm: fn(&Path),
    ) -> Failed {
        arm(src);
        serial_hook::set(serial);
        let _ = super::super::files::budgets::take();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            restage(conn, paths, config, snap)
        }));
        let budgets = super::super::files::budgets::take();
        serial_hook::set(false);
        let at_refusal = faults::at_refusal();
        let hash_hold_ran_out = faults::hash_hold_ran_out();
        let refusal_wait_ran_out = faults::refusal_wait_ran_out();
        faults::set(Faults::default());
        bound_hook::set(None);
        let (error, panicked) = match outcome {
            Ok(Ok(id)) => (format!("staged as set {id}"), false),
            Ok(Err(e)) => (e.to_string(), false),
            Err(p) => (
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default(),
                true,
            ),
        };
        let (id, status): (i64, String) = conn
            .query_row(
                "SELECT id, status FROM stage_sets ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let tar_outcome = tar_outcome(conn, id);
        let recorded: Vec<String> = conn
            .prepare("SELECT staging_path FROM stage_slices WHERE stage_set_id = ?1")
            .unwrap()
            .query_map(params![id], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|p| p.unwrap())
            .collect();
        let all: Vec<String> = conn
            .prepare("SELECT staging_path FROM stage_slices")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|p| p.unwrap())
            .collect();
        let mut unrecorded = Vec::new();
        for entry in fs::read_dir(&config.staging.directory).unwrap() {
            let path = entry.unwrap().path().to_string_lossy().into_owned();
            if !all.contains(&path) {
                unrecorded.push(path);
            }
        }
        Failed {
            // The set's own name, made generic: `{uuid}_v1_s{id}`.
            error: error.replace(&format!("_s{id}."), "_s#."),
            panicked,
            status: Some(status),
            tar_outcome,
            budgets,
            unrecorded,
            recorded_rows: recorded.len() as i64,
            at_refusal,
            hash_hold_ran_out,
            refusal_wait_ran_out,
        }
    }

    /// The tree staged with `compression`, then failed with `arm` serially
    /// and on threads in turn, in one home — within two minutes, or the
    /// test fails (a pipeline that does not stop hangs here).
    fn failing_stages(compression: &'static str, arm: fn(&Path)) -> (Failed, Failed) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let tmp = TempDir::new().unwrap();
            let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
            config.defaults.slice_size = S.to_string();
            config.defaults.compression = compression.to_string();
            tree(&src);
            let snap = snapshot_create(&conn, "unit1", &config).unwrap();
            let serial = fail_once(&conn, &paths, &config, snap, &src, true, arm);
            let parallel = fail_once(&conn, &paths, &config, snap, &src, false, arm);
            let _ = tx.send((serial, parallel));
        });
        rx.recv_timeout(Duration::from_secs(180))
            .expect("the failed stages returned within three minutes")
    }

    /// A failure at a slice of about ten, serially and on threads: the same
    /// error, the set not staged, tar's report saying failed, no `.age` and
    /// no row left.
    fn fails_the_same(compression: &'static str, arm: fn(&Path)) -> Failed {
        let (serial, parallel) = failing_stages(compression, arm);
        same_failure(&serial, &parallel);
        parallel
    }

    fn same_failure(serial: &Failed, parallel: &Failed) {
        for f in [serial, parallel] {
            assert!(f.budgets.0 >= 1, "the stage made its budgets: {f:?}");
            assert_eq!(f.budgets.1, 0, "no credit outlived the stage: {f:?}");
        }
        assert!(!serial.error.is_empty(), "{serial:?}");
        assert!(!serial.error.starts_with("staged as set"), "{serial:?}");
        assert_eq!(serial.error, parallel.error);
        for f in [serial, parallel] {
            assert!(!f.panicked, "{f:?}");
            assert_ne!(f.status.as_deref(), Some("staged"), "{f:?}");
            assert_eq!(f.tar_outcome.as_deref(), Some("failed"), "{f:?}");
            assert!(f.unrecorded.is_empty(), "{f:?}");
            assert_eq!(f.recorded_rows, 0, "{f:?}");
        }
    }

    /// A failure met only once tar's stream has ended: the last slice's
    /// file cannot be written (the unit far under the plaintext budget, so
    /// its last slice's bytes reach the encryption only as the cutter
    /// closes it, after tar has exited). tar's report says failed, serially
    /// and on threads, as for a failure met while the stream is read.
    #[test]
    fn a_failure_at_the_last_slice_is_failed_in_tars_report() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let tmp = TempDir::new().unwrap();
            let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
            config.defaults.slice_size = S.to_string();
            tree(&src);
            let snap = snapshot_create(&conn, "unit1", &config).unwrap();
            let staged = stage_again(&conn, &paths, &config, snap, false);
            let whole = (capture(&conn, &paths, staged), tar_outcome(&conn, staged));
            let mut runs = Vec::new();
            for serial in [true, false] {
                faults::set(Faults {
                    fail_write_at: Some(whole.0.num_slices as u64),
                    ..Faults::default()
                });
                runs.push(fail_once(
                    &conn,
                    &paths,
                    &config,
                    snap,
                    &src,
                    serial,
                    |_| {},
                ));
            }
            let _ = tx.send((whole, runs));
        });
        let ((whole, outcome), runs) = rx
            .recv_timeout(Duration::from_secs(180))
            .expect("the failed stages returned within three minutes");
        // Positive control: staged whole, the report says complete, and
        // the unit is several slices under one block each.
        assert_eq!(outcome.as_deref(), Some("complete"));
        assert!(whole.num_slices >= 6, "{}", whole.num_slices);
        assert!(whole.stream_bytes < (super::super::files::PLAIN_BUDGET as i64));
        same_failure(&runs[0], &runs[1]);
        let last = format!(".{}.tar.age", whole.num_slices);
        assert!(
            runs[1].error.contains("cannot write staged slice")
                && runs[1].error.contains(&last)
                && runs[1].error.contains("No space left on device"),
            "{:?}",
            runs[1]
        );
    }

    #[test]
    fn a_full_disk_at_slice_three_fails_the_stage_the_same_on_threads() {
        let f = fails_the_same("none", |_| {
            faults::set(Faults {
                fail_write_at: Some(3),
                ..Faults::default()
            })
        });
        assert!(
            f.error.contains("cannot write staged slice")
                && f.error.contains(".3.tar.age")
                && f.error.matches("No space left on device").count() == 1,
            "{f:?}"
        );
    }

    #[test]
    fn a_frame_that_does_not_decode_fails_the_stage_the_same_on_threads() {
        let f = fails_the_same("zstd", |_| files::pack_hook::arm());
        assert!(f.error.contains("decodes to"), "{f:?}");
    }

    /// Slice 3 sealed wrong, each way (`files`' own test holds the control):
    /// the stage fails with slice 3's refusal, serially and on threads.
    #[test]
    fn a_slice_that_does_not_read_back_fails_the_stage_the_same_on_threads() {
        for compression in ["none", "zstd"] {
            let f = fails_the_same(compression, |_| {
                faults::set(Faults {
                    bend_cut_at: Some(3),
                    ..Faults::default()
                })
            });
            assert!(
                f.error
                    .contains(".3.tar.age: read back through its own encryption"),
                "{f:?}"
            );
            for arm in [
                (|_: &Path| {
                    faults::set(Faults {
                        lose_end_at: Some(3),
                        ..Faults::default()
                    })
                }) as fn(&Path),
                |_| {
                    faults::set(Faults {
                        bend_cipher_at: Some(3),
                        ..Faults::default()
                    })
                },
            ] {
                let f = fails_the_same(compression, arm);
                assert!(
                    f.error
                        .contains(".3.tar.age: its ciphertext does not decrypt"),
                    "{f:?}"
                );
            }
        }
    }

    #[test]
    fn a_packed_slice_past_the_bound_fails_the_stage_the_same_on_threads() {
        let f = fails_the_same("zstd", |_| bound_hook::set(Some(100)));
        assert!(f.error.contains("past the bound"), "{f:?}");
    }

    /// The late file, whole again, and set to shrink once `a0.txt`, the
    /// first file, has passed: tar archives it short, and the reader
    /// refuses the stream at its header ("the member holds 11 bytes; the
    /// list says 50000"), after slices were staged.
    ///
    /// The shrink lands before tar has opened z-late.bin, always. The hook
    /// runs on the reader's thread once a0.txt's row is out, about 5 KiB
    /// into the stream; z-late.bin's header is at about 365 KiB. tar can be
    /// ahead of the reader by no more than the reader's buffer
    /// ([`crate::tar::stream::CHUNK`], 64 KiB: a header is read to its
    /// exact length, data through `fill_buf`), the pipe (64 KiB: neither
    /// tapectl nor tar resizes it) and tar's record (10 KiB): about 140 KiB,
    /// so tar is still inside c-run.bin or before it. (Triggered at
    /// c-run.bin, about 95 KiB before the late file, tar could have read
    /// z-late.bin whole first, exited 0, and left the refusal to step 5's
    /// recheck; or been inside it, and said "File shrank". Both happened.)
    /// Not later than a0.txt either: the tests that hold a slice or the
    /// member hasher need the refusal inside the eight slices in flight.
    fn shrink_late(src: &Path) {
        thread_local! {
            /// z-late.bin's mtime as the snapshot recorded it.
            static RECORDED: std::cell::Cell<Option<std::time::SystemTime>> =
                const { std::cell::Cell::new(None) };
        }
        let late = src.join("z-late.bin");
        // Put the file back as the snapshot has it: its bytes and its mtime.
        // The rewrite alone would move the mtime, and a moved mtime refuses
        // a version's first stage before tar starts (review 16 WP-12),
        // which is not the refusal these tests are about. Still whole, the
        // file has the snapshot's mtime; shrunk by an earlier run, it has
        // not, and the one noted then is put back.
        let meta = fs::metadata(&late).unwrap();
        if meta.len() == 50_000 {
            RECORDED.set(Some(meta.modified().unwrap()));
        }
        fs::write(&late, mixed_bytes(50_000, 11)).unwrap();
        let recorded = RECORDED
            .get()
            .expect("the first arming finds the file whole");
        fs::File::options()
            .write(true)
            .open(&late)
            .unwrap()
            .set_modified(recorded)
            .unwrap();
        row_hook::on("a0.txt", move || {
            fs::write(&late, b"shorter now").unwrap();
        });
    }

    /// The stream refused after slices were staged: a late file shrunk
    /// before tar reached it ([`shrink_late`]). The two runs' errors are
    /// held to naming the file and refusing; the rest as every failure.
    #[test]
    fn a_stream_refused_after_slices_fails_the_stage_the_same_on_threads() {
        let (serial, parallel) = failing_stages("none", shrink_late);
        for f in [&serial, &parallel] {
            assert!(
                f.error.contains("z-late.bin")
                    && f.error.to_lowercase().contains("nothing was staged"),
                "{f:?}"
            );
            assert!(!f.panicked, "{f:?}");
            assert_ne!(f.status.as_deref(), Some("staged"), "{f:?}");
            // tar refused the stream itself (exit 1), or the reader
            // refused it first. Never "complete" (tar exited 0, and step
            // 5's recheck refused): [`shrink_late`] shrinks z-late.bin
            // before tar can have opened it, so tar never reads it whole.
            assert!(
                matches!(f.tar_outcome.as_deref(), Some("failed" | "files_changed")),
                "{f:?}"
            );
            assert!(f.unrecorded.is_empty(), "{f:?}");
            assert_eq!(f.recorded_rows, 0, "{f:?}");
        }
    }

    /// Slice 3's writer holds its sync for five seconds, while the reader
    /// reads on to the late file and refuses the stream.
    fn hold_three(fail_sync_at: Option<u64>) {
        faults::set(Faults {
            hold_seal: Some(Hold {
                held: 3,
                until: u64::MAX,
                limit: Duration::from_secs(5),
            }),
            fail_sync_at,
            ..Faults::default()
        });
    }

    /// The stage's error is the first failure in slice order (#601), as
    /// serially, not whichever thread noticed first: slice 3's sync fails
    /// once it has been held past the reader's refusal of the stream, and
    /// the stage fails with slice 3's error on threads as it does serially
    /// (where slice 3 is synced before the reader reads on).
    #[test]
    fn a_slice_failed_before_the_streams_refusal_is_the_stages_error() {
        let f = fails_the_same("none", |src| {
            shrink_late(src);
            hold_three(Some(3));
        });
        assert!(
            f.error.contains("cannot sync") && f.error.contains(".3.tar.age"),
            "{f:?}"
        );
        assert!(!f.error.contains("z-late.bin"), "{f:?}");
        // Positive control: held and not failed, slice 3 is no failure, and
        // the stage on threads fails with the refusal the reader met while
        // slice 3 was held.
        let (_, parallel) = failing_stages("none", |src| {
            shrink_late(src);
            hold_three(None);
        });
        assert!(
            parallel.error.contains("z-late.bin") && !parallel.error.contains("cannot sync"),
            "{parallel:?}"
        );
    }

    /// The files' tree of tiny members (#601): thousands of files of 0 or
    /// 1 byte, a hard-link pair, an empty file and a member run across
    /// slices.
    fn tiny_tree(src: &Path) {
        fs::create_dir_all(src.join("t")).unwrap();
        for i in 0..3000 {
            let body: &[u8] = if i % 2 == 0 { b"" } else { b"x" };
            fs::write(src.join(format!("t/f{i:05}")), body).unwrap();
        }
        fs::write(src.join("u-run.bin"), mixed_bytes(2 * S + 777, 31)).unwrap();
        fs::write(src.join("v-linked.bin"), mixed_bytes(5000, 32)).unwrap();
        fs::hard_link(src.join("v-linked.bin"), src.join("w-link.bin")).unwrap();
        fs::write(src.join("x-empty"), b"").unwrap();
    }

    /// Thousands of tiny files, each its own range for the member hasher:
    /// the file table (each member's sha256 among the rest), the id map,
    /// the cut and the frames are the serial staging's, whose reader hashed
    /// every file itself; and the hasher was asked for every file's range
    /// on threads and for none serially (the seam's own control).
    #[test]
    fn thousands_of_tiny_files_stage_byte_for_byte() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let tmp = TempDir::new().unwrap();
            let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
            config.defaults.slice_size = S.to_string();
            tiny_tree(&src);
            let snap = snapshot_create(&conn, "unit1", &config).unwrap();
            let mut runs = Vec::new();
            for serial in [true, false] {
                let seals = std::sync::Arc::default();
                faults::set(Faults {
                    seals: std::sync::Arc::clone(&seals),
                    ..Faults::default()
                });
                let id = stage_again(&conn, &paths, &config, snap, serial);
                faults::set(Faults::default());
                let asked = seals.0.lock().unwrap().hashed_files;
                runs.push((capture(&conn, &paths, id), asked));
            }
            let _ = tx.send(runs);
        });
        let runs = rx
            .recv_timeout(Duration::from_secs(180))
            .expect("the stagings returned within three minutes");
        let (serial, asked_serially) = &runs[0];
        let (parallel, asked) = &runs[1];
        let files = serial
            .files
            .iter()
            .filter(|r| r.kind == crate::volume::filetable::Kind::File)
            .count();
        assert!(files > 3000, "{files} files");
        assert!(
            serial.files.iter().any(|r| r.link.is_some()),
            "the hard link"
        );
        assert!(
            serial.slices.iter().any(|s| s.continues),
            "a member run across slices"
        );
        assert!(serial
            .files
            .iter()
            .all(|r| r.kind != crate::volume::filetable::Kind::File || r.sha256.is_some()));
        assert_eq!(
            *asked_serially, 0,
            "serially the reader hashes every file itself"
        );
        assert_eq!(
            *asked, files as u64,
            "on threads the hasher takes every file"
        );
        assert_eq!(serial, parallel);
    }

    /// The parity tests' positive control: one bit of one file's digest
    /// from the member hasher flipped, and the staging on threads is no
    /// longer the serial one (its file table differs, or the recheck of a
    /// file inside the racy window refuses it) — the comparison sees the
    /// hasher's digests.
    #[test]
    fn a_digest_bent_by_the_member_hasher_is_told_apart() {
        let tmp = TempDir::new().unwrap();
        let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
        config.defaults.slice_size = S.to_string();
        tree(&src);
        let snap = snapshot_create(&conn, "unit1", &config).unwrap();
        let serial = capture(
            &conn,
            &paths,
            stage_again(&conn, &paths, &config, snap, true),
        );
        faults::set(Faults {
            bend_digest: Some(2),
            ..Faults::default()
        });
        serial_hook::set(false);
        let bent = restage(&conn, &paths, &config, snap);
        faults::set(Faults::default());
        match bent {
            Ok(id) => assert_ne!(serial.files, capture(&conn, &paths, id).files),
            Err(e) => assert!(
                e.to_string()
                    .contains("hashed differently on disk than in the stream")
                    || e.to_string().contains("BITROT"),
                "{e}"
            ),
        }
    }

    /// The stream refused while the member hasher still has files to hash:
    /// it is held at the second file's range while the reader reads on to
    /// the late file shrunk under tar, and the refusal is not recorded
    /// until the hasher is held there; the hold ends with the refusal
    /// (#638: a 3 s clock ran out on a loaded runner). The stage fails as
    /// the serial one does, under the harness's timeout, with no credit
    /// lent past it.
    #[test]
    fn a_stream_refused_with_files_still_to_hash_fails_the_same() {
        // A safety cap only: the refusal ends the hold. Under the
        // harness's three minutes whichever way the hold ends.
        const CAP: Duration = Duration::from_secs(60);
        let (serial, parallel) = failing_stages("none", |src| {
            shrink_late(src);
            faults::set(Faults {
                hash_hold: Some(Hold {
                    held: 2,
                    until: u64::MAX,
                    limit: CAP,
                }),
                ..Faults::default()
            });
        });
        // Either wait running out at its cap is said first, before any
        // reading taken after it: a refusal that waited the cap for the
        // hasher to reach its hold, or a hold that ran out before the
        // refusal (the refusal waited on the hasher, a defect). Either may
        // instead be a runner too slow to say (inconclusive).
        assert!(
            !parallel.refusal_wait_ran_out,
            "the member hasher had not reached its hold at the second file {CAP:?} \
             after the refusal: either it was never asked for that range, or the \
             runner is too slow for this test to say (inconclusive): {parallel:?}"
        );
        assert!(
            !parallel.hash_hold_ran_out,
            "the member hasher's hold ran out at its {CAP:?} cap before the refusal \
             reached the stage: either the refusal waits on the hasher, or the \
             runner is too slow for this test to say (inconclusive): {parallel:?}"
        );
        for f in [&serial, &parallel] {
            assert!(
                f.error.contains("z-late.bin")
                    && f.error.to_lowercase().contains("nothing was staged"),
                "{f:?}"
            );
            assert!(!f.panicked, "{f:?}");
            assert!(f.unrecorded.is_empty(), "{f:?}");
            assert_eq!(f.recorded_rows, 0, "{f:?}");
            assert_eq!(f.budgets.1, 0, "no credit outlived the stage: {f:?}");
        }
        // The refusal reached the stage while the hasher was still held at
        // the second file: the reader had asked for every file before
        // z-late.bin, so their ranges were still to hash.
        assert_eq!(parallel.at_refusal, Some((2, false)), "{parallel:?}");
        assert_eq!(
            serial.at_refusal,
            Some((0, false)),
            "no hasher serially: {serial:?}"
        );
    }

    /// The member hasher panicking (on threads only; serially there is
    /// none): the stage panics with the hasher's own message, under the
    /// harness's timeout, no `.age` left without its row, no credit lent.
    #[test]
    fn a_panic_in_the_member_hasher_panics_the_stage_and_returns() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let tmp = TempDir::new().unwrap();
            let (conn, paths, mut config, src) = setup_unit_with_excludes(&tmp, vec![]);
            config.defaults.slice_size = S.to_string();
            tree(&src);
            let snap = snapshot_create(&conn, "unit1", &config).unwrap();
            let f = fail_once(&conn, &paths, &config, snap, &src, false, |_| {
                faults::set(Faults {
                    hash_panic_at: Some(3),
                    ..Faults::default()
                })
            });
            let _ = tx.send(f);
        });
        let f = rx
            .recv_timeout(Duration::from_secs(180))
            .expect("the stage returned within three minutes");
        assert!(f.panicked, "{f:?}");
        assert_eq!(
            f.error, "injected panic as the member hasher takes file 3",
            "{f:?}"
        );
        assert!(f.unrecorded.is_empty(), "{f:?}");
        assert_eq!(f.budgets.1, 0, "no credit outlived the stage: {f:?}");
    }

    /// A panic as slice 3 begins: the stage panics, serially and on
    /// threads, with the panic's own message (not the thread scope's), and
    /// returns; no `.age` is left without its row.
    #[test]
    fn a_panic_at_slice_three_panics_the_stage_and_returns() {
        fn panic_at_three(_: &Path) {
            faults::set(Faults {
                panic_at: Some(3),
                ..Faults::default()
            })
        }
        let (serial, parallel) = failing_stages("none", panic_at_three);
        for f in [&serial, &parallel] {
            assert!(f.panicked, "{f:?}");
            assert_eq!(f.error, "injected panic as slice 3 begins", "{f:?}");
            assert!(f.unrecorded.is_empty(), "{f:?}");
            assert_eq!(f.budgets.1, 0, "no credit outlived the stage: {f:?}");
        }
        // Serially slices 1 and 2 were recorded before slice 3 began; on
        // threads, those whose files were synced by then.
        assert_eq!(serial.recorded_rows, 2, "{serial:?}");
        assert!(parallel.recorded_rows <= 2, "{parallel:?}");
    }
}
