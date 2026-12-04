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
        "SELECT p.path, fv.kind, fv.size_bytes FROM {} WHERE fv.snapshot_id = ?1",
        crate::db::files::VERSION_FILES
    ))?;
    let mut recorded: Vec<(String, FileKind, i64)> = stmt
        .query_map(params![snapshot_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, FileKind>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let dotfile = crate::unit::dotfile::UNIT_DOTFILE;
    if !recorded.iter().any(|(p, _, _)| p == dotfile) {
        // Not content: listed at the size it has now.
        recorded.push((dotfile.to_string(), FileKind::Regular, 0));
    }
    recorded.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    recorded.dedup_by(|a, b| a.0 == b.0);

    let mut entries = Vec::with_capacity(recorded.len());
    for (i, (path, kind, recorded_size)) in recorded.into_iter().enumerate() {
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
            })
            .map_err(TapectlError::Io)?;
        Ok(Route::Thread { tx: Some(tx), rx })
    }
}

/// How many slices may be finished and not yet recorded before the reader
/// waits for the oldest (#601): each is a file being synced.
const MAX_UNRECORDED: usize = 4;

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
    pub(crate) totals: Totals,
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
            totals: Totals::default(),
        }
    }

    /// Hand `msg` to the encryption, and record what has finished.
    fn send(&mut self, msg: ToSlice) -> Result<()> {
        match &mut self.route {
            Route::Inline(e) => {
                if let Some(done) = e.handle(msg)? {
                    self.unrecorded.push_back(done);
                }
            }
            Route::Thread { tx, rx } => {
                let sent = tx.as_ref().map(|tx| tx.send(msg).is_ok());
                if sent != Some(true) {
                    return Err(stopped(rx, &mut self.unrecorded));
                }
                take_finished(rx, &mut self.unrecorded)?;
            }
        }
        self.record_ready()
    }

    /// Send the gathered block on.
    fn send_block(&mut self) -> Result<()> {
        match self.block.take() {
            Some(block) if !block.bytes.is_empty() => self.send(ToSlice::Bytes(Arc::new(block))),
            _ => Ok(()),
        }
    }

    /// Record the oldest finished slices whose files are synced, and wait
    /// for the oldest when too many are waiting.
    fn record_ready(&mut self) -> Result<()> {
        while let Some(front) = self.unrecorded.front() {
            if !front.sealing.is_ready() && self.unrecorded.len() <= MAX_UNRECORDED {
                break;
            }
            let done = self.unrecorded.pop_front().expect("a front");
            self.record(done)?;
        }
        Ok(())
    }

    /// The stream has ended and the cutter closed its last slice: wait for
    /// every slice and record it. What the staging's slices came to.
    pub(crate) fn finish(mut self) -> Result<Totals> {
        self.send_block()?;
        if let Route::Thread { tx, rx } = &mut self.route {
            drop(tx.take());
            for msg in rx.iter() {
                match msg {
                    FromSlice::Done(done) => self.unrecorded.push_back(done),
                    FromSlice::Failed(e) => return Err(e),
                }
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

    /// A finished slice, once its file is synced: dropped from the page
    /// cache, held to the packed bound, and recorded.
    fn record(&mut self, done: Done) -> Result<()> {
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
        super::record_encrypted_slice(
            self.conn,
            BusyPolicy::DEFAULT,
            self.stage_set_id,
            n as i64,
            continues,
            &path,
            &info,
        )?;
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

/// Take what the encryption has finished, without waiting; its failure, if
/// it failed.
fn take_finished(rx: &mpsc::Receiver<FromSlice>, into: &mut VecDeque<Done>) -> Result<()> {
    loop {
        match rx.try_recv() {
            Ok(FromSlice::Done(done)) => into.push_back(done),
            Ok(FromSlice::Failed(e)) => return Err(e),
            Err(_) => return Ok(()),
        }
    }
}

/// The encryption stopped taking the stream: why, as it said.
fn stopped(rx: &mpsc::Receiver<FromSlice>, into: &mut VecDeque<Done>) -> TapectlError {
    for msg in rx.iter() {
        match msg {
            FromSlice::Done(done) => into.push_back(done),
            FromSlice::Failed(e) => return e,
        }
    }
    TapectlError::Other(
        "the thread encrypting the slices stopped without saying why; nothing was staged".into(),
    )
}

impl Slices for StagedSlices<'_> {
    fn begin(&mut self, n: u64, continues: bool) -> Result<()> {
        (self.on_slice)(n);
        self.send(ToSlice::Begin { n, continues })
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.block.is_none() {
                self.block = Some(Block::new(Some(&self.budget)));
            }
            let block = self.block.as_mut().expect("made above");
            let take = block.room().min(bytes.len());
            block.bytes.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if block.room() == 0 {
                self.send_block()?;
            }
        }
        Ok(())
    }

    fn end(&mut self, n: u64) -> Result<()> {
        self.send_block()?;
        self.ended = n;
        self.send(ToSlice::End { n })
    }
}

/// The stream reader's sink: the cutter, the rows, and progress.
pub(crate) struct StageSink<S> {
    pub(crate) cutter: Cutter<S>,
    pub(crate) rows: Vec<Row>,
}

impl<S: Slices> Sink for StageSink<S> {
    fn member(&mut self, start: u64, len: u64) -> Result<u64> {
        self.cutter.member(start, len)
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

    fn tail(&mut self, start: u64, len: u64) -> Result<()> {
        self.cutter.tail(start, len).map(|_| ())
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
