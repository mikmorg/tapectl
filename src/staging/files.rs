//! Every file `stage create` creates under the staging directory, and the
//! only way it creates one (issue #370, ADR-0012 amendment 2026-10-06
//! item 4: the staging device holds no plaintext).
//!
//! [`StagingDir`] has exactly two ways to create a file:
//!
//! - [`StagingDir::prepare`]'s writability probe, `.tapectl-stage-probe-<pid>`,
//!   holding a fixed string and removed at once;
//! - [`StagingDir::create_slice`], a `{base}.{N}.tar.age` whose bytes are
//!   age ciphertext from its first byte: the slice's cut of the tar stream
//!   is written into an age stream in memory (packed first, in memory, when
//!   the staging is compressed: `staging::pack`) and only its ciphertext
//!   reaches the file.
//!
//! tar never writes under the staging directory either: it writes its
//! stream to standard output (`tar::writer::spawn_archive`, `--file=-`),
//! and its file list is in the tapectl home. So plaintext on the staging
//! device is not something this module avoids writing, it is something it
//! has no way to write. The proof has three layers (ADR-0012, 2026-10-06
//! amendment item 4): this construction, pinned by the tests below
//! (`stage_create` creates no file but through here, and tar's argv names
//! its archive as standard output);
//! an inotify audit of a real stage (`staging::plaintext_audit`); and a
//! raw-image scan with a deleted canary (`scripts/plaintext-scan.sh`).
//!
//! Every other file any command creates under the staging root, and why it
//! carries no plaintext of the archive:
//!
//! | Path under staging | Created by | Contents |
//! |---|---|---|
//! | `sessions/<label>-<uuid>/` ID thunk, system guide, `RESTORE.sh`, front index, seal marker | `volume::build` (`materialize`) | the public zones written to tape in plaintext; no names, by the isolation invariant (`volume-format-v3.md` §2) |
//! | `sessions/<label>-<uuid>/layout.json` | `volume::build` | the Layout: positions, sizes, ciphertext hashes, staging paths of `.age` slices |
//! | `sessions/<label>-<uuid>/` tenant and operator envelopes, operator envelope backup | `volume::build` (`materialize_envelope_streaming`; the backup is a byte copy) | age ciphertext, encrypted as the tar is built |
//! | `clone-<label>-<unit uuid>/slice_<id>.dat`, `compact-<label>/slice_<id>.dat` | `volume read-slices`, `volume compact-read` | `.age` slices copied off tape: ciphertext |
//! | the `TAPECTL_TEST_PAUSE_AFTER_SEAL` marker | a test hook, at the path the variable names | the word `parked` |
//!
//! The write's `catalog.db` and tar's file list, both plaintext, are made
//! under `<home>/tmp` (`staging::home_work_dir`), never here.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::pass_count::Sha256;
use sha2::Digest;

use super::pack::{self, Packer, Packing};
use super::{build_encryptor, make_durable, staging_io_error, EncryptedSliceInfo};
use crate::error::{Result, TapectlError};

/// The staging directory, as `stage create` writes into it.
#[derive(Clone)]
pub(crate) struct StagingDir {
    root: PathBuf,
    /// Set when each slice's ciphertext is written and synced on a thread
    /// of its own (#601): the bytes that thread may hold.
    threads: Option<Budget>,
}

impl StagingDir {
    /// Make sure `stage create` can use `root` at all: create it if it is
    /// missing, then prove it is writable by creating (and at once removing)
    /// a file in it (issue #354).
    ///
    /// Writability is tested by doing the write, the way `config check`'s
    /// `policy::depth_check::check_staging` does, because mode bits lie under
    /// root, ACLs and read-only mounts. Without the probe an unwritable
    /// directory passed every check here and failed only once staging began.
    pub(crate) fn prepare(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)
            .map_err(|e| staging_io_error("cannot create staging directory", root, e))?;
        let probe = root.join(format!(".tapectl-stage-probe-{}", std::process::id()));
        fs::write(&probe, b"tapectl stage create probe")
            .map_err(|e| staging_io_error("cannot write to staging directory", root, e))?;
        let _ = fs::remove_file(&probe);
        Ok(Self {
            root: root.to_path_buf(),
            threads: None,
        })
    }

    /// Create slice `n` of the staging `base` (`staging::archive_base_name`)
    /// as `{base}.{n}.tar.age`, encrypted to `recipients`, packed first when
    /// `packing` says so. Everything written to the returned writer is the
    /// slice's cut; the file receives only its age ciphertext.
    pub(crate) fn create_slice(
        &self,
        base: &str,
        n: u64,
        recipients: &[String],
        packing: Option<Packing>,
    ) -> Result<SliceWriter> {
        if base.is_empty() || base.contains('/') || base.starts_with('.') {
            return Err(TapectlError::Other(format!(
                "refusing a staged slice name built from {base:?}"
            )));
        }
        let path = self.root.join(slice_file_name(base, n));
        // The recipients are parsed before the file exists, so a bad key
        // leaves nothing behind.
        let encryptor = build_encryptor(recipients)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| staging_io_error("cannot create staged slice", &path, e))?;
        match &self.threads {
            None => SliceWriter::over(path, file, encryptor, packing, n),
            Some(budget) => SliceWriter::over_threaded(path, file, encryptor, packing, n, budget),
        }
    }

    /// The same directory, its slices' ciphertext written and synced each on
    /// a thread of its own, holding at most `budget`'s bytes in flight (#601).
    pub(crate) fn threaded(&self, budget: Budget) -> StagingDir {
        StagingDir {
            root: self.root.clone(),
            threads: Some(budget),
        }
    }
}

/// The suffix of every staged slice's file: a cut of the tar stream, age
/// ciphertext (`staging::clean` finds leftovers by it).
pub(crate) const SLICE_SUFFIX: &str = ".tar.age";

/// `{base}.{n}.tar.age`.
pub(crate) fn slice_file_name(base: &str, n: u64) -> String {
    format!("{base}.{n}{SLICE_SUFFIX}")
}

fn slice_io_error(path: &Path, e: io::Error) -> TapectlError {
    staging_io_error("cannot write staged slice", path, e)
}

/// [`slice_io_error`]'s text as an `io::Error` of the same kind, for the
/// `Write` impl, whose errors travel up as `io::Error` (the slicer's `?`
/// makes them `TapectlError::Io`, which prints its text once). `StorageFull`
/// stays `StorageFull`; the errno is in the text.
fn slice_write_error(path: &Path, e: io::Error) -> io::Error {
    let kind = e.kind();
    io::Error::new(kind, slice_io_error(path, e).to_string())
}

// --- the bytes between the staging's threads (#601) --------------------------

/// The most one [`Block`] carries: the slice file's writes are this size,
/// as its 1 MiB `BufWriter` made them before #601.
pub(crate) const BLOCK_BYTES: usize = 1 << 20;

/// The plaintext a stage holds in flight between the stream reader and the
/// slice's encryption and hash (#601), and, apart, the ciphertext between
/// the encryption and the slice file's writer and hash. Each side is its own
/// budget, so neither waits on the other's: the reader waits only on the
/// encryption, and the encryption only on the file's writer.
pub(crate) const PLAIN_BUDGET: u64 = 16 << 20;
pub(crate) const CIPHER_BUDGET: u64 = 16 << 20;

/// Bytes that may be in flight at once on one side of a stage: every
/// [`Block`] made against it holds its capacity until it is dropped by the
/// last thread that reads it. A thread that wants a block when the budget is
/// spent waits for one to be dropped.
#[derive(Clone)]
pub(crate) struct Budget(Arc<BudgetState>);

struct BudgetState {
    free: Mutex<u64>,
    freed: Condvar,
}

impl Budget {
    pub(crate) fn new(bytes: u64) -> Self {
        assert!(
            bytes >= 2 * BLOCK_BYTES as u64,
            "a budget holds at least two blocks"
        );
        let budget = Self::of(bytes);
        #[cfg(test)]
        budgets::note(&budget, bytes);
        budget
    }

    /// Whether every credit taken from it has been given back, of the
    /// `bytes` it began with.
    #[cfg(test)]
    pub(crate) fn is_whole(&self, bytes: u64) -> bool {
        *self.0.free.lock().unwrap() == bytes
    }

    fn of(bytes: u64) -> Self {
        Budget(Arc::new(BudgetState {
            free: Mutex::new(bytes),
            freed: Condvar::new(),
        }))
    }

    fn take(&self, n: u64) -> Credit {
        let mut free = self.0.free.lock().unwrap_or_else(|p| p.into_inner());
        while *free < n {
            free = self.0.freed.wait(free).unwrap_or_else(|p| p.into_inner());
        }
        *free -= n;
        Credit {
            budget: self.clone(),
            n,
        }
    }
}

/// A block's share of its [`Budget`], given back when the block is dropped.
struct Credit {
    budget: Budget,
    n: u64,
}

impl Drop for Credit {
    fn drop(&mut self) {
        let state = &self.budget.0;
        *state.free.lock().unwrap_or_else(|p| p.into_inner()) += self.n;
        state.freed.notify_all();
    }
}

/// Up to [`BLOCK_BYTES`] of a slice, plaintext or ciphertext, on its way
/// between threads. Shared (an `Arc`) by the threads that read it, never
/// copied: the encryption and the plaintext's hash read one block, the file's
/// writer and the ciphertext's hash another.
pub(crate) struct Block {
    pub(crate) bytes: Vec<u8>,
    _credit: Option<Credit>,
}

/// A block several threads read.
pub(crate) type Shared = Arc<Block>;

impl Block {
    /// An empty block, waiting for `budget`'s room when there is one.
    pub(crate) fn new(budget: Option<&Budget>) -> Block {
        Block {
            _credit: budget.map(|b| b.take(BLOCK_BYTES as u64)),
            bytes: Vec::with_capacity(BLOCK_BYTES),
        }
    }

    /// Room left before the block is full.
    pub(crate) fn room(&self) -> usize {
        BLOCK_BYTES.saturating_sub(self.bytes.len())
    }

    /// `bytes` copied into a block of their own, outside any budget (a
    /// borrowed write).
    fn copy_of(bytes: &[u8]) -> Shared {
        Arc::new(Block {
            bytes: bytes.to_vec(),
            _credit: None,
        })
    }
}

/// sha256 on its own thread, fed the blocks themselves, so hashing the
/// plaintext and the ciphertext runs beside encryption instead of after it
/// (issue #364: one core used to do read, hash, encrypt and hash in turn).
/// The channel is bounded, so at most `HASH_QUEUE` blocks wait.
struct HashThread {
    tx: Option<SyncSender<Shared>>,
    handle: Option<JoinHandle<String>>,
}

const HASH_QUEUE: usize = 8;

impl HashThread {
    fn spawn() -> Self {
        let (tx, rx) = sync_channel::<Shared>(HASH_QUEUE);
        let handle = std::thread::spawn(move || {
            let mut h = Sha256::new();
            for block in rx {
                h.update(&block.bytes);
            }
            format!("{:x}", h.finalize())
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn feed(&mut self, block: Shared) {
        if let Some(tx) = &self.tx {
            // The receiver only goes away with this struct.
            let _ = tx.send(block);
        }
    }

    fn finish(mut self) -> String {
        drop(self.tx.take());
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for HashThread {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// What the slice file's writer thread is sent.
enum FileMsg {
    /// The next ciphertext.
    Data(Shared),
    /// The slice is whole: sync it. A channel closed without it is an
    /// unfinished slice, abandoned.
    Finish,
}

/// A slice file written whole and synced, with its length and the sha256
/// of its bytes.
struct Sealed {
    file: fs::File,
    len: u64,
    sha256: String,
}

/// Why a slice file's writer stopped short.
enum FileStop {
    /// A write of its ciphertext failed.
    Write(io::Error),
    /// Its sync failed (`make_durable`'s own error).
    Sync(TapectlError),
    /// It was abandoned unfinished.
    Abandoned,
}

type FileEnd = std::result::Result<Sealed, FileStop>;

/// The slice file's writer, on a thread of its own (#601): each block
/// written, then handed to the ciphertext's hash; at [`FileMsg::Finish`],
/// the file and its directory entry synced (issue #409).
fn write_slice_file(
    path: PathBuf,
    mut file: fs::File,
    n: u64,
    rx: mpsc::Receiver<FileMsg>,
    hooks: super::Carried,
) -> FileEnd {
    hooks.install();
    #[cfg(not(test))]
    let _ = n;
    let mut hasher = HashThread::spawn();
    let mut len = 0u64;
    loop {
        match rx.recv() {
            Ok(FileMsg::Data(block)) => {
                #[cfg(test)]
                if faults::fail_write_at() == Some(n) {
                    return Err(FileStop::Write(io::Error::from_raw_os_error(28)));
                }
                file.write_all(&block.bytes).map_err(FileStop::Write)?;
                len += block.bytes.len() as u64;
                hasher.feed(block);
            }
            Ok(FileMsg::Finish) => break,
            Err(_) => return Err(FileStop::Abandoned),
        }
    }
    #[cfg(test)]
    faults::hold_seal(n);
    #[cfg(test)]
    faults::fail_sync(n, &path).map_err(FileStop::Sync)?;
    make_durable(&file, &path).map_err(FileStop::Sync)?;
    #[cfg(test)]
    faults::synced(n);
    Ok(Sealed {
        file,
        len,
        sha256: hasher.finish(),
    })
}

/// Where a slice's ciphertext goes from its [`CipherSink`].
enum CipherOut {
    /// Written on the encrypting thread itself, as before #601 (and the
    /// serial baseline the parallel staging is held to).
    Inline {
        file: fs::File,
        hasher: HashThread,
        len: u64,
    },
    /// Sent to the slice file's writer thread.
    Thread {
        tx: Option<mpsc::Sender<FileMsg>>,
        handle: Option<JoinHandle<FileEnd>>,
    },
}

/// The file end of a slice: ciphertext only, gathered into blocks of
/// [`BLOCK_BYTES`], each written and hashed on its way.
struct CipherSink {
    /// The slice's number (a test's faults are set by it).
    #[cfg_attr(not(test), allow(dead_code))]
    n: u64,
    block: Option<Block>,
    budget: Option<Budget>,
    out: CipherOut,
}

impl CipherSink {
    /// Send the gathered block on (none when it is empty).
    fn send_block(&mut self) -> io::Result<()> {
        let Some(block) = self.block.take() else {
            return Ok(());
        };
        if block.bytes.is_empty() {
            return Ok(());
        }
        let block = Arc::new(block);
        match &mut self.out {
            CipherOut::Inline { file, hasher, len } => {
                #[cfg(test)]
                if faults::fail_write_at() == Some(self.n) {
                    return Err(io::Error::from_raw_os_error(28));
                }
                file.write_all(&block.bytes)?;
                *len += block.bytes.len() as u64;
                hasher.feed(block);
                Ok(())
            }
            CipherOut::Thread { tx, handle } => {
                let sent = tx
                    .as_ref()
                    .map(|tx| tx.send(FileMsg::Data(block)).is_ok())
                    .unwrap_or(false);
                if sent {
                    return Ok(());
                }
                // The writer stopped: its own error, as the inline write
                // would have raised it.
                drop(tx.take());
                Err(match handle.take().map(join_file) {
                    Some(Err(FileStop::Write(e))) => e,
                    Some(Err(FileStop::Sync(e))) => io::Error::other(e.to_string()),
                    _ => io::Error::other("the slice file's writer stopped"),
                })
            }
        }
    }

    /// The slice's last ciphertext is in: send what is gathered, and seal
    /// the file — synced here when written inline, or by its writer thread.
    fn seal(mut self, path: &Path) -> Result<SealEnd> {
        self.send_block().map_err(|e| slice_io_error(path, e))?;
        let out = std::mem::replace(
            &mut self.out,
            CipherOut::Thread {
                tx: None,
                handle: None,
            },
        );
        match out {
            CipherOut::Inline { file, hasher, len } => {
                #[cfg(test)]
                faults::fail_sync(self.n, path)?;
                make_durable(&file, path)?;
                Ok(SealEnd::Ready(Ok(Sealed {
                    file,
                    len,
                    sha256: hasher.finish(),
                })))
            }
            CipherOut::Thread { tx, handle } => {
                let Some(handle) = handle else {
                    return Err(slice_io_error(
                        path,
                        io::Error::other("the slice file's writer stopped"),
                    ));
                };
                match tx {
                    Some(tx) if tx.send(FileMsg::Finish).is_ok() => Ok(SealEnd::Pending(handle)),
                    _ => Ok(SealEnd::Ready(join_file(handle))),
                }
            }
        }
    }
}

impl Write for CipherSink {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let n = buf.len();
        while !buf.is_empty() {
            if self.block.is_none() {
                self.block = Some(Block::new(self.budget.as_ref()));
            }
            let block = self.block.as_mut().expect("made above");
            let take = block.room().min(buf.len());
            block.bytes.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
            if block.room() == 0 {
                self.send_block()?;
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_block()
    }
}

impl Drop for CipherSink {
    fn drop(&mut self) {
        // Unsealed: the writer is told nothing more, so it abandons the
        // slice, and is waited for before the caller removes the file.
        if let CipherOut::Thread { tx, handle } = &mut self.out {
            drop(tx.take());
            if let Some(h) = handle.take() {
                let _ = h.join();
            }
        }
    }
}

/// A writer thread's end; its panic is the caller's.
fn join_file(handle: JoinHandle<FileEnd>) -> FileEnd {
    handle
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// The age stream of one slice.
type AgeStream = age::stream::StreamWriter<CipherSink>;

/// What a slice's cut goes into: the age stream itself, or a packer whose
/// frame goes into it (`staging::pack`).
enum Body {
    Plain(AgeStream),
    Packed(Box<Packer<AgeStream>>, Packing),
}

/// How a slice's file ends.
enum SealEnd {
    Ready(FileEnd),
    Pending(JoinHandle<FileEnd>),
}

/// A slice whose cut is all encrypted ([`SliceWriter::finish_encrypting`]),
/// its file being finished and synced. [`Sealing::wait`] gives its sizes and
/// hashes and the synced file. Dropped without waiting — a stage that
/// failed — it waits for its writer and removes the file, so a stage that
/// fails leaves no slice it did not record.
pub(crate) struct Sealing {
    path: PathBuf,
    plain_size: i64,
    sha256_plain: String,
    packed_size: Option<u64>,
    end: Option<SealEnd>,
}

impl Sealing {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether [`Sealing::wait`] would return at once.
    pub(crate) fn is_ready(&self) -> bool {
        match &self.end {
            Some(SealEnd::Pending(h)) => h.is_finished(),
            _ => true,
        }
    }

    /// Wait for the slice's file to be written and synced: its sizes and
    /// hashes, and the file. A slice whose file could not be finished is
    /// removed.
    pub(crate) fn wait(mut self) -> Result<(EncryptedSliceInfo, fs::File)> {
        let end = match self.end.take().expect("a slice is waited for once") {
            SealEnd::Ready(end) => end,
            SealEnd::Pending(h) => join_file(h),
        };
        match end {
            Ok(Sealed { file, len, sha256 }) => Ok((
                EncryptedSliceInfo {
                    plain_size: self.plain_size,
                    sha256_plain: std::mem::take(&mut self.sha256_plain),
                    encrypted_size: len as i64,
                    sha256_encrypted: sha256,
                    packed_size: self.packed_size,
                },
                file,
            )),
            Err(stop) => {
                let _ = fs::remove_file(&self.path);
                Err(match stop {
                    FileStop::Write(e) => slice_io_error(&self.path, e),
                    FileStop::Sync(e) => e,
                    FileStop::Abandoned => TapectlError::Other(format!(
                        "staged slice {}: its file's writer stopped before the slice was whole",
                        self.path.display()
                    )),
                })
            }
        }
    }
}

impl Drop for Sealing {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            if let SealEnd::Pending(h) = end {
                let _ = h.join();
            }
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// One staged slice being written: its cut in, age ciphertext to the file.
/// [`SliceWriter::finish`] completes the frame (when packed) and the age
/// stream, syncs the file and its directory entry (issue #409), and returns
/// the slice's sizes and hashes. A packed slice is decoded again as it is
/// packed, and a slice whose frame does not decode to its cut is refused
/// (D15). A writer dropped without finishing, or whose finish fails,
/// removes its file, so a stage that fails partway leaves no half-written
/// `.age` behind.
pub(crate) struct SliceWriter {
    path: PathBuf,
    body: Option<Body>,
    plain: Option<HashThread>,
    plain_len: u64,
}

impl SliceWriter {
    /// A slice named `path` whose ciphertext goes to `file`, already open,
    /// written on the calling thread.
    fn over(
        path: PathBuf,
        file: fs::File,
        encryptor: age::Encryptor,
        packing: Option<Packing>,
        n: u64,
    ) -> Result<Self> {
        let sink = CipherSink {
            n,
            block: None,
            budget: None,
            out: CipherOut::Inline {
                file,
                hasher: HashThread::spawn(),
                len: 0,
            },
        };
        Self::around(path, sink, encryptor, packing)
    }

    /// As [`SliceWriter::over`], the ciphertext written and synced on a
    /// thread of its own, holding at most `budget`'s bytes (#601).
    fn over_threaded(
        path: PathBuf,
        file: fs::File,
        encryptor: age::Encryptor,
        packing: Option<Packing>,
        n: u64,
        budget: &Budget,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let hooks = super::Carried::capture();
        let thread_path = path.clone();
        let handle = std::thread::Builder::new()
            .name(format!("tapectl-slice-file-{n}"))
            .spawn(move || write_slice_file(thread_path, file, n, rx, hooks));
        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_file(&path);
                return Err(slice_io_error(&path, e));
            }
        };
        let sink = CipherSink {
            n,
            block: None,
            budget: Some(budget.clone()),
            out: CipherOut::Thread {
                tx: Some(tx),
                handle: Some(handle),
            },
        };
        Self::around(path, sink, encryptor, packing)
    }

    fn around(
        path: PathBuf,
        sink: CipherSink,
        encryptor: age::Encryptor,
        packing: Option<Packing>,
    ) -> Result<Self> {
        let stream = match encryptor.wrap_output(sink) {
            Ok(stream) => stream,
            Err(e) => {
                let _ = fs::remove_file(&path);
                return Err(slice_io_error(&path, e));
            }
        };
        let body = match packing {
            None => Body::Plain(stream),
            Some(p) => match Packer::new(p, stream) {
                Ok(packer) => Body::Packed(Box::new(packer), p),
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    return Err(slice_io_error(&path, e));
                }
            },
        };
        Ok(SliceWriter {
            path,
            body: Some(body),
            plain: Some(HashThread::spawn()),
            plain_len: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The next block of the slice's cut, packed when the staging is
    /// compressed, encrypted, and handed to the cut's hash without a copy.
    pub(crate) fn write_block(&mut self, block: Shared) -> io::Result<()> {
        let body = self
            .body
            .as_mut()
            .ok_or_else(|| io::Error::other("slice already finished"))?;
        // Past the 1 MiB block the disk filling up surfaces here, mid-slice
        // (issue #465): name the slice, as `finish` does.
        match body {
            Body::Plain(stream) => stream.write_all(&block.bytes),
            Body::Packed(packer, _) => packer.write_all(&packer_bytes(&block.bytes)),
        }
        .map_err(|e| slice_write_error(&self.path, e))?;
        self.plain_len += block.bytes.len() as u64;
        if let Some(plain) = self.plain.as_mut() {
            plain.feed(block);
        }
        Ok(())
    }

    /// Finish the slice: the frame's end when it is packed, then the age
    /// stream's last chunk (without it the file hashes fine but cannot be
    /// decrypted), then a sync of the file and of the directory entry that
    /// names it, and the slice dropped from the page cache (issue #417).
    /// The staging itself finishes a slice in two steps, on two threads
    /// (`finish_encrypting`, then `Sealing::wait`); this is both, here.
    #[cfg(test)]
    pub(crate) fn finish(self) -> Result<EncryptedSliceInfo> {
        let path = self.path.clone();
        let (info, file) = self.finish_encrypting()?.wait()?;
        // Issue #417: synced, so its pages are clean; the next read of
        // this slice is a tape write, possibly hours away, and a stage
        // writes a cartridge's worth of them through the page cache.
        crate::util::drop_cached(&file, &path);
        Ok(info)
    }

    /// Finish the slice's frame and age stream, and check the frame (D15);
    /// the file is finished and synced by the time [`Sealing::wait`]
    /// returns — here, or on the file's writer thread (#601).
    pub(crate) fn finish_encrypting(mut self) -> Result<Sealing> {
        let body = self.body.take().expect("a SliceWriter finishes once");
        let plain = self.plain.take().expect("a SliceWriter finishes once");
        let finished = (|| {
            let (stream, decoded) = match body {
                Body::Plain(stream) => (stream, None),
                Body::Packed(packer, p) => {
                    let (stream, decoded) =
                        packer.finish().map_err(|e| slice_io_error(&self.path, e))?;
                    (stream, Some((decoded, p)))
                }
            };
            let sha256_plain = plain.finish();
            let mut packed_bytes = None;
            if let Some((decoded, p)) = decoded {
                // D15: what was hashed is what goes to tape.
                if decoded.len != self.plain_len || decoded.sha256 != sha256_plain {
                    return Err(TapectlError::Other(format!(
                        "staged slice {}: packed with {} at level {}, it decodes to {} bytes of sha256 {}, and its cut was {} bytes of sha256 {}. A slice whose packed bytes are not its cut is never kept; nothing was staged.",
                        self.path.display(),
                        p.algorithm.name(),
                        p.level,
                        decoded.len,
                        decoded.sha256,
                        self.plain_len,
                        sha256_plain
                    )));
                }
                packed_bytes = Some(decoded.packed_len);
            }
            let sink = stream.finish().map_err(|e| slice_io_error(&self.path, e))?;
            let end = sink.seal(&self.path)?;
            Ok(Sealing {
                path: self.path.clone(),
                plain_size: self.plain_len as i64,
                sha256_plain,
                packed_size: packed_bytes,
                end: Some(end),
            })
        })();
        if finished.is_err() {
            let _ = fs::remove_file(&self.path);
        }
        finished
    }
}

/// The bytes a packer is given: the cut's own, or in a test the bent copy
/// `pack_hook` asks for.
fn packer_bytes(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(test)]
    if let Some(bent) = pack_hook::bend(bytes) {
        return std::borrow::Cow::Owned(bent);
    }
    std::borrow::Cow::Borrowed(bytes)
}

impl Write for SliceWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_block(Block::copy_of(buf))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.body.as_mut() {
            Some(Body::Plain(s)) => s.flush().map_err(|e| slice_write_error(&self.path, e)),
            Some(Body::Packed(p, _)) => p.flush().map_err(|e| slice_write_error(&self.path, e)),
            None => Ok(()),
        }
    }
}

impl Drop for SliceWriter {
    fn drop(&mut self) {
        if let Some(body) = self.body.take() {
            // The writer thread is waited for (the sink's drop) before the
            // file goes.
            drop(body);
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Test-only: bend the bytes a packed slice's packer is given (never the
/// cut's own hash), the way a packer that lost a byte would: the positive
/// control of D15's check.
#[cfg(test)]
pub(crate) mod pack_hook {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    thread_local! {
        static ARMED: RefCell<Arc<AtomicBool>> = RefCell::new(Arc::default());
    }

    /// Flip one bit of the next write a packer on this thread, or on a
    /// staging thread this one starts (`staging::Carried`), is given.
    pub(crate) fn arm() {
        ARMED.with(|a| a.borrow().store(true, Ordering::SeqCst));
    }

    pub(super) fn bend(buf: &[u8]) -> Option<Vec<u8>> {
        if buf.is_empty() || !ARMED.with(|a| a.borrow().swap(false, Ordering::SeqCst)) {
            return None;
        }
        let mut v = buf.to_vec();
        v[0] ^= 1;
        Some(v)
    }

    /// This thread's switch, for a staging thread to carry.
    pub(crate) fn share() -> Arc<AtomicBool> {
        ARMED.with(|a| a.borrow().clone())
    }

    /// Take `armed` as this thread's switch.
    pub(crate) fn adopt(armed: Arc<AtomicBool>) {
        ARMED.with(|a| *a.borrow_mut() = armed);
    }
}

/// Test-only: every budget made on this thread, and what it began with, so
/// a test asserts no credit outlives a stage.
#[cfg(test)]
pub(crate) mod budgets {
    use std::cell::RefCell;

    use super::Budget;

    thread_local! {
        static MADE: RefCell<Vec<(Budget, u64)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(budget: &Budget, bytes: u64) {
        MADE.with(|m| m.borrow_mut().push((budget.clone(), bytes)));
    }

    /// The budgets made on this thread since the last call: how many, and
    /// how many of them still lend a credit.
    pub(crate) fn take() -> (usize, usize) {
        let made = MADE.with(|m| std::mem::take(&mut *m.borrow_mut()));
        let lent = made.iter().filter(|(b, n)| !b.is_whole(*n)).count();
        (made.len(), lent)
    }
}

/// A test's injected panic as slice `n`'s encryption begins (#601's error
/// matrix); nothing in any other build.
pub(crate) fn injected_panic(n: u64) {
    #[cfg(test)]
    if faults::panic_at() == Some(n) {
        panic!("injected panic as slice {n} begins");
    }
    let _ = n;
}

/// Test-only: faults injected into a stage at a given slice (#601's error
/// matrix), set on the test's thread and carried to the staging threads it
/// starts (`staging::Carried`).
#[cfg(test)]
pub(crate) mod faults {
    use std::cell::RefCell;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Debug, Default, Clone)]
    pub(crate) struct Faults {
        /// The slice whose file's first write fails, as a full disk does.
        pub(crate) fail_write_at: Option<u64>,
        /// A held seal: slice `held`'s writer, before it syncs, waits for
        /// slice `until`'s writer to have synced, or for `limit` at most.
        pub(crate) hold_seal: Option<Hold>,
        /// The slice whose encryption panics as it begins.
        pub(crate) panic_at: Option<u64>,
        /// The slice whose file's sync fails, as an io error does.
        pub(crate) fail_sync_at: Option<u64>,
        /// The member hasher panics as the `n`th file's range is asked.
        pub(crate) hash_panic_at: Option<u64>,
        /// The member hasher waits, as the `held`th file's range is asked,
        /// for slice `until` to sync or the stream's refusal to reach the
        /// stage, or `limit` at most. On threads, the refusal is not
        /// recorded until the hasher waits there, or `limit` at most
        /// (#638: a hasher starved of CPU had taken no range yet).
        pub(crate) hash_hold: Option<Hold>,
        /// One bit of the `n`th file's digest flipped (0-based): the parity
        /// tests' positive control.
        pub(crate) bend_digest: Option<usize>,
        /// The slices synced on writer threads, and whether a held seal
        /// gave up waiting: shared with the test that set them.
        pub(crate) seals: Arc<(Mutex<Seals>, Condvar)>,
    }

    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Hold {
        pub(crate) held: u64,
        pub(crate) until: u64,
        pub(crate) limit: Duration,
    }

    #[derive(Debug, Default)]
    pub(crate) struct Seals {
        pub(crate) synced: Vec<u64>,
        pub(crate) timed_out: bool,
        /// The files' data ranges the member hasher was asked for.
        pub(crate) hashed_files: u64,
        /// The member hasher's hold ([`Faults::hash_hold`]) has ended.
        pub(crate) hash_released: bool,
        /// At the stream's refusal: the ranges the hasher had taken, and
        /// whether its hold had ended ([`stream_refused`]).
        pub(crate) at_refusal: Option<(u64, bool)>,
        /// The member hasher's hold ended at its `limit`, not on its
        /// condition: whatever a test reads of it after is inconclusive.
        pub(crate) hash_hold_ran_out: bool,
        /// The member hasher is waiting in its hold.
        pub(crate) hash_parked: bool,
        /// The stream's refusal reached the stage ([`stream_refused`]).
        pub(crate) refused: bool,
        /// The refusal gave up, at the hold's `limit`, waiting for the
        /// member hasher to reach its hold.
        pub(crate) refusal_wait_ran_out: bool,
    }

    thread_local! {
        static FAULTS: RefCell<Arc<Mutex<Faults>>> = RefCell::new(Arc::default());
    }

    /// Set this thread's faults (and its staging threads').
    pub(crate) fn set(faults: Faults) {
        FAULTS.with(|f| *f.borrow().lock().unwrap() = faults);
    }

    fn get() -> Faults {
        FAULTS.with(|f| f.borrow().lock().unwrap().clone())
    }

    pub(crate) fn fail_write_at() -> Option<u64> {
        get().fail_write_at
    }

    /// On slice `n`'s writer, before its sync: wait as [`Faults::hold_seal`]
    /// says.
    pub(crate) fn hold_seal(n: u64) {
        let f = get();
        let Some(hold) = f.hold_seal.filter(|h| h.held == n) else {
            return;
        };
        let (seals, cv) = &*f.seals;
        let deadline = Instant::now() + hold.limit;
        let mut s = seals.lock().unwrap();
        while !s.synced.contains(&hold.until) {
            let now = Instant::now();
            if now >= deadline {
                s.timed_out = true;
                return;
            }
            s = cv.wait_timeout(s, deadline - now).unwrap().0;
        }
    }

    /// Slice `n`'s sync, failed when [`Faults::fail_sync_at`] names it.
    pub(crate) fn fail_sync(n: u64, path: &std::path::Path) -> crate::error::Result<()> {
        if get().fail_sync_at == Some(n) {
            return Err(super::super::staging_io_error(
                "cannot sync",
                path,
                std::io::Error::from_raw_os_error(5),
            ));
        }
        Ok(())
    }

    /// On the member hasher, as the `n`th file's range is asked.
    pub(crate) fn member_hash(n: u64) {
        let f = get();
        f.seals.0.lock().unwrap().hashed_files += 1;
        if f.hash_panic_at == Some(n) {
            panic!("injected panic as the member hasher takes file {n}");
        }
        let Some(hold) = f.hash_hold.filter(|h| h.held == n) else {
            return;
        };
        let (seals, cv) = &*f.seals;
        let deadline = Instant::now() + hold.limit;
        let mut s = seals.lock().unwrap();
        s.hash_parked = true;
        cv.notify_all();
        while !s.synced.contains(&hold.until) && !s.refused {
            let now = Instant::now();
            if now >= deadline {
                s.timed_out = true;
                s.hash_hold_ran_out = true;
                break;
            }
            s = cv.wait_timeout(s, deadline - now).unwrap().0;
        }
        s.hash_released = true;
    }

    /// On the stage's thread, as a refusal of the stream reaches it (the
    /// reader's, or tar's own exit after the stream ended): what the
    /// member hasher had taken by then, and whether it was still held.
    /// Under a [`Faults::hash_hold`] on threads, it first waits for the
    /// hasher to reach its hold (`limit` at most), and the hold then ends.
    pub(crate) fn stream_refused() {
        let f = get();
        let (seals, cv) = &*f.seals;
        let mut s = seals.lock().unwrap();
        if let Some(hold) = f.hash_hold {
            if !super::super::serial_hook::get() {
                let deadline = Instant::now() + hold.limit;
                while !s.hash_parked {
                    let now = Instant::now();
                    if now >= deadline {
                        s.refusal_wait_ran_out = true;
                        break;
                    }
                    s = cv.wait_timeout(s, deadline - now).unwrap().0;
                }
            }
        }
        s.at_refusal = Some((s.hashed_files, s.hash_released));
        s.refused = true;
        cv.notify_all();
    }

    /// This thread's [`Seals::hash_hold_ran_out`].
    pub(crate) fn hash_hold_ran_out() -> bool {
        get().seals.0.lock().unwrap().hash_hold_ran_out
    }

    /// This thread's [`Seals::refusal_wait_ran_out`].
    pub(crate) fn refusal_wait_ran_out() -> bool {
        get().seals.0.lock().unwrap().refusal_wait_ran_out
    }

    /// This thread's [`Seals::at_refusal`].
    pub(crate) fn at_refusal() -> Option<(u64, bool)> {
        get().seals.0.lock().unwrap().at_refusal
    }

    /// On the member hasher, its digests made.
    pub(crate) fn bend_digests(digests: &mut [[u8; 32]]) {
        if let Some(d) = get().bend_digest.and_then(|n| digests.get_mut(n)) {
            d[0] ^= 1;
        }
    }

    /// On slice `n`'s writer, once it has synced.
    pub(crate) fn synced(n: u64) {
        let f = get();
        let (seals, cv) = &*f.seals;
        seals.lock().unwrap().synced.push(n);
        cv.notify_all();
    }

    pub(crate) fn panic_at() -> Option<u64> {
        get().panic_at
    }

    pub(crate) fn share() -> Arc<Mutex<Faults>> {
        FAULTS.with(|f| f.borrow().clone())
    }

    pub(crate) fn adopt(faults: Arc<Mutex<Faults>>) {
        FAULTS.with(|f| *f.borrow_mut() = faults);
    }
}

/// The most a slice's packed frame may hold: `slice_size` plus the
/// algorithm's stated worst growth (`volume-format-v3.md` §3.4, §3.5).
pub(crate) fn packed_bound(slice_size: u64) -> u64 {
    slice_size + pack::worst_growth(slice_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn recipient() -> (age::pq::Identity, Vec<String>) {
        let id = age::pq::Identity::generate();
        let pk = id.to_public().to_string();
        (id, vec![pk])
    }

    #[test]
    fn a_slice_file_holds_ciphertext_that_decrypts_to_what_was_written() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (id, recipients) = recipient();
        let plain: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut w = dir.create_slice("abc_v1_s1", 1, &recipients, None).unwrap();
        w.write_all(&plain[..1000]).unwrap();
        w.write_all(&plain[1000..]).unwrap();
        let path = w.path().to_path_buf();
        let info = w.finish().unwrap();

        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"age-encryption.org/v1\n"));
        assert_eq!(info.encrypted_size, bytes.len() as i64);
        assert_eq!(
            info.sha256_encrypted,
            format!("{:x}", Sha256::digest(&bytes))
        );
        assert_eq!(info.plain_size, plain.len() as i64);
        assert_eq!(info.sha256_plain, format!("{:x}", Sha256::digest(&plain)));

        let mut out = Vec::new();
        age::Decryptor::new(&bytes[..])
            .unwrap()
            .decrypt(std::iter::once(&id as &dyn age::Identity))
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, plain);
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "the probe is gone; only the slice remains"
        );
    }

    /// Issue #417: a finished slice — synced, so clean — is dropped from the
    /// page cache; its next reader is a tape write, maybe hours away.
    #[test]
    fn a_finished_slice_is_dropped_from_the_page_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (_id, recipients) = recipient();
        let mut w = dir.create_slice("abc_v1_s1", 1, &recipients, None).unwrap();
        w.write_all(b"slice bytes").unwrap();
        let path = w.path().to_path_buf();
        crate::util::page_cache_log::take();
        w.finish().unwrap();
        assert_eq!(crate::util::page_cache_log::take(), [path]);
    }

    #[test]
    fn an_unfinished_slice_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (_, recipients) = recipient();
        let mut w = dir.create_slice("abc_v1_s1", 1, &recipients, None).unwrap();
        w.write_all(b"half a slice").unwrap();
        let path = w.path().to_path_buf();
        assert!(path.exists());
        drop(w);
        assert!(!path.exists(), "a dropped, unfinished slice is removed");
    }

    #[test]
    fn a_bad_recipient_key_errors_before_any_file_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let err = dir
            .create_slice("abc_v1_s1", 1, &["not-an-age-key".to_string()], None)
            .err()
            .expect("a malformed recipient is refused");
        assert!(matches!(err, TapectlError::NotARecipient { .. }), "{err:?}");
        assert!(err.to_string().contains("is not an age recipient"), "{err}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// Issue #354 (a), kept by #370: the staging filesystem filling up while
    /// a slice is written names the slice and the operation, and the cause
    /// once. The ciphertext goes to `/dev/full`, where every write is ENOSPC;
    /// the slice's own path is a name in the temp directory, so removing it
    /// on failure never touches the device.
    #[test]
    fn a_full_staging_filesystem_names_the_slice_once() {
        let Ok(full) = fs::OpenOptions::new().write(true).open("/dev/full") else {
            eprintln!("skipping: no /dev/full");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("abc_v1_s1.1.tar.age");
        let (_, recipients) = recipient();
        let mut w = SliceWriter::over(
            path.clone(),
            full,
            build_encryptor(&recipients).unwrap(),
            None,
            1,
        )
        .unwrap();
        w.write_all(&[7u8; 200_000]).unwrap();
        let err = w.finish().err().expect("every write to /dev/full fails");
        let msg = err.to_string();
        assert!(
            msg.contains("cannot write staged slice") && msg.contains(&*path.to_string_lossy()),
            "names the operation and the slice: {msg}"
        );
        assert_eq!(
            msg.matches("No space left on device").count(),
            1,
            "the cause, printed once: {msg}"
        );
        assert!(Path::new("/dev/full").exists(), "the device is untouched");
    }

    /// Issue #465 item 3: past the 1 MiB `BufWriter` the disk filling up
    /// surfaces from `write` itself, in the middle of a slice, and that
    /// error used to reach the operator bare — `No space left on device (os
    /// error 28)`, naming no slice. It names the operation and the slice
    /// once, like the one `finish` raises, and keeps its kind.
    #[test]
    fn a_full_staging_filesystem_mid_slice_names_the_slice_once() {
        let Ok(full) = fs::OpenOptions::new().write(true).open("/dev/full") else {
            eprintln!("skipping: no /dev/full");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("abc_v1_s1.1.tar.age");
        let (_, recipients) = recipient();
        let mut w = SliceWriter::over(
            path.clone(),
            full,
            build_encryptor(&recipients).unwrap(),
            None,
            1,
        )
        .unwrap();
        // Random-looking bytes: age does not compress, so 4 MiB in is more
        // than the buffer holds whatever the framing adds.
        let chunk: Vec<u8> = (0..65_536u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let mut failed = None;
        for _ in 0..64 {
            if let Err(e) = w.write_all(&chunk) {
                failed = Some(e);
                break;
            }
        }
        let err = failed.expect("a write past the buffer reaches /dev/full and fails");
        assert_eq!(err.kind(), io::ErrorKind::StorageFull, "{err:?}");
        let operator: TapectlError = err.into();
        let msg = operator.to_string();
        assert!(
            msg.contains("cannot write staged slice") && msg.contains(&*path.to_string_lossy()),
            "names the operation and the slice: {msg}"
        );
        assert_eq!(
            msg.matches("No space left on device").count(),
            1,
            "the cause, printed once: {msg}"
        );
    }

    /// The production source of `name`'s body in `file`'s non-test part
    /// (every `#[cfg(test)]` module dropped, issue #654's shared cut).
    fn body_of(src: &str, name: &str) -> String {
        let prod = crate::source_walk::production_text(src);
        let start = prod.find(name).unwrap_or_else(|| panic!("no {name}"));
        let end = prod[start..].find("\n}\n").unwrap() + start;
        prod[start..end].to_string()
    }

    /// Issue #370, by construction: `stage_create` creates no file itself —
    /// every file it makes under staging comes from `StagingDir` — and this
    /// module creates files in exactly two places, the probe and the slice.
    #[test]
    fn stage_create_creates_files_only_through_the_staging_dir() {
        const CREATES: [&str; 5] = [
            "fs::write(",
            "File::create(",
            "OpenOptions",
            "fs::copy(",
            "create_new(",
        ];
        let stage = body_of(include_str!("mod.rs"), "fn stage_create_inner(");
        for call in CREATES {
            assert!(
                !stage.contains(call),
                "stage_create_inner must not call {call}: files under staging come \
                 from StagingDir only"
            );
        }
        // The slices come from the cutter's sink (`staging::archive`), which
        // creates nothing itself either.
        // archive.rs has an inline `#[cfg(test)]` statement (the bound hook's
        // `let`) well before its test-only modules: the cut drops the
        // modules only (issue #654's shared cut, every `#[cfg(test)]` module
        // wherever it stands), or the scan stops short of the production code
        // after the inline item.
        let archive = crate::source_walk::production_text(include_str!("archive.rs"));
        // The cut blanks a dropped module to its newlines, so a line count
        // cannot tell the cuts apart: a production needle placed after the
        // inline item can (`went_quiet`, past the first `#[cfg(test)]`).
        const PAST_INLINE: &str = "fn went_quiet(";
        assert!(
            archive.contains(PAST_INLINE) && archive.contains(".create_slice("),
            "positive control: the scan covers archive.rs's production code past its \
             inline cfg(test) item"
        );
        let early = include_str!("archive.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(
            !early.contains(PAST_INLINE),
            "positive control: the old split, at the first #[cfg(test)], stopped short of it"
        );
        // And the cut's own control: a creation placed after the inline
        // item and before the test-only modules is inside what is scanned.
        let planted =
            "a\n#[cfg(test)]\nlet x = 1;\nfs::write(p, b)\n#[cfg(test)]\npub(crate) mod hook {}\n";
        let scanned = crate::source_walk::production_text(planted);
        assert!(CREATES.iter().any(|c| scanned.contains(c)), "{scanned}");
        let missed = planted.split("#[cfg(test)]").next().unwrap();
        assert!(!CREATES.iter().any(|c| missed.contains(c)), "{missed}");
        for call in CREATES {
            assert!(
                !archive.contains(call),
                "staging::archive must not call {call}: files under staging come \
                 from StagingDir only"
            );
        }
        assert!(
            stage.contains("files::StagingDir::prepare(")
                && stage.contains("archive::StagedSlices")
                && archive.contains(".create_slice("),
            "positive control: stage_create_inner goes through StagingDir"
        );
        let src = include_str!("files.rs");
        let prod = crate::source_walk::production_text(src);
        let creations: usize = CREATES.iter().map(|c| prod.matches(c).count()).sum();
        let prepare = body_of(src, "pub(crate) fn prepare(");
        let create_slice = body_of(src, "pub(crate) fn create_slice(");
        assert_eq!(prepare.matches("fs::write(").count(), 1, "the probe");
        assert_eq!(
            create_slice.matches("OpenOptions").count()
                + create_slice.matches("create_new(").count(),
            2,
            "the slice, opened create_new"
        );
        assert_eq!(
            creations, 3,
            "files.rs creates nothing else: {creations} calls"
        );
    }

    /// Issue #370, by construction: tar's argv for the archive names no path
    /// under the staging directory: the archive is `--file=-`, standard
    /// output, and it is named once.
    #[test]
    fn tar_is_given_standard_output_as_its_archive() {
        let body = body_of(include_str!("../tar/writer.rs"), "pub fn create_args(");
        assert!(body.contains(r#""--file=-""#), "{body}");
        assert_eq!(body.matches("\"--file=").count(), 1, "one archive argument");
    }

    /// D15's check, its positive control: a packer given a bent byte makes
    /// a frame that decodes to something other than the cut, and the slice
    /// is refused and removed.
    #[test]
    fn a_packed_slice_that_does_not_decode_to_its_cut_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (_, recipients) = recipient();
        for algorithm in [
            pack::Algorithm::Gzip,
            pack::Algorithm::Xz,
            pack::Algorithm::Zstd,
        ] {
            let p = Packing {
                algorithm,
                level: algorithm.default_level(),
            };
            let mut w = dir
                .create_slice("abc_v1_s1", 1, &recipients, Some(p))
                .unwrap();
            w.write_all(b"a cut whose bytes are packed as they are")
                .unwrap();
            let info = w.finish().unwrap();
            assert!(info.packed_size.is_some());
            fs::remove_file(tmp.path().join("abc_v1_s1.1.tar.age")).unwrap();

            let mut w = dir
                .create_slice("abc_v1_s1", 1, &recipients, Some(p))
                .unwrap();
            let path = w.path().to_path_buf();
            pack_hook::arm();
            w.write_all(b"a cut whose bytes are bent on their way into the packer")
                .unwrap();
            let err = w
                .finish()
                .err()
                .expect("the frame does not decode to the cut");
            let msg = err.to_string();
            assert!(
                msg.contains(algorithm.name()) && msg.contains("decodes to"),
                "{msg}"
            );
            // #592 2-5: a lost line continuation once left a run of spaces.
            assert!(!msg.contains("  "), "no run of spaces in: {msg}");
            assert!(!path.exists(), "the refused slice is removed");
        }
    }

    /// A packed slice decrypts to a frame the algorithm's own tool reads.
    #[test]
    fn a_packed_slice_decrypts_to_one_frame_of_its_cut() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (id, recipients) = recipient();
        let cut: Vec<u8> = b"words again "
            .iter()
            .cycle()
            .take(200_000)
            .copied()
            .collect();
        let p = Packing {
            algorithm: pack::Algorithm::Zstd,
            level: 3,
        };
        let mut w = dir
            .create_slice("abc_v1_s1", 1, &recipients, Some(p))
            .unwrap();
        w.write_all(&cut).unwrap();
        let path = w.path().to_path_buf();
        let info = w.finish().unwrap();
        assert_eq!(info.plain_size, cut.len() as i64);
        assert_eq!(info.sha256_plain, format!("{:x}", Sha256::digest(&cut)));
        let bytes = fs::read(&path).unwrap();
        let mut frame = Vec::new();
        age::Decryptor::new(&bytes[..])
            .unwrap()
            .decrypt(std::iter::once(&id as &dyn age::Identity))
            .unwrap()
            .read_to_end(&mut frame)
            .unwrap();
        assert_eq!(info.packed_size, Some(frame.len() as u64));
        assert!(frame.len() < cut.len() / 10);
        assert_eq!(zstd::decode_all(&frame[..]).unwrap(), cut);
    }

    #[test]
    fn a_name_that_could_leave_the_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StagingDir::prepare(tmp.path()).unwrap();
        let (_, recipients) = recipient();
        for base in ["../x", "a/b", "", ".hidden"] {
            assert!(
                dir.create_slice(base, 1, &recipients, None).is_err(),
                "{base:?}"
            );
        }
    }
}
