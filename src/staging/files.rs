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
use super::reread::{self, Rereader, ToReread};
use super::{build_noting_encryptor, make_durable, staging_io_error, EncryptedSliceInfo};
use crate::crypto::sealing::{HeaderFault, HeldKey, NotedKey};
use crate::error::{Result, TapectlError};

/// The staging directory, as `stage create` writes into it.
#[derive(Clone)]
pub(crate) struct StagingDir {
    root: PathBuf,
    /// Set when each slice's ciphertext is written and synced on a thread
    /// of its own (#601): the bytes that thread may hold.
    threads: Option<Budget>,
    /// Reads every slice back before it is kept (`staging::reread`).
    reread: Arc<Rereader>,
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
            reread: Arc::new(Rereader::new(Vec::new())),
        })
    }

    /// The same directory, every slice's header also proved to open with
    /// each of `held`: the secret files this host has of the keys the slices
    /// are sealed to.
    pub(crate) fn opened_by(self, held: Vec<HeldKey>) -> StagingDir {
        StagingDir {
            reread: Arc::new(Rereader::new(held)),
            ..self
        }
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
        let (encryptor, key) = build_noting_encryptor(recipients)?;
        #[cfg(test)]
        let (encryptor, key) = if faults::doubles_a_stanza_at() == Some(n) {
            let twice: Vec<String> = recipients[..1].iter().chain(recipients).cloned().collect();
            build_noting_encryptor(&twice)?
        } else {
            (encryptor, key)
        };
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| staging_io_error("cannot create staged slice", &path, e))?;
        let slice = Slice {
            path,
            n,
            encryptor,
            key,
            recipients: recipients.len(),
            packing,
            reread: self.reread.clone(),
        };
        match &self.threads {
            None => SliceWriter::over(slice, file),
            Some(budget) => SliceWriter::over_threaded(slice, file, budget),
        }
    }

    /// The same directory, its slices' ciphertext written and synced each on
    /// a thread of its own, holding at most `budget`'s bytes in flight (#601).
    pub(crate) fn threaded(&self, budget: Budget) -> StagingDir {
        StagingDir {
            root: self.root.clone(),
            threads: Some(budget),
            reread: self.reread.clone(),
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
        Self::unbudgeted(bytes.to_vec())
    }

    /// `bytes` as a block outside any budget.
    pub(super) fn unbudgeted(bytes: Vec<u8>) -> Shared {
        Arc::new(Block {
            bytes,
            _credit: None,
        })
    }
}

/// sha256 on its own thread, fed the blocks themselves, so hashing the
/// plaintext and the ciphertext runs beside encryption instead of after it
/// (issue #364: one core used to do read, hash, encrypt and hash in turn).
/// The channel is bounded, so at most `HASH_QUEUE` blocks wait.
pub(super) struct HashThread {
    tx: Option<SyncSender<Shared>>,
    handle: Option<JoinHandle<String>>,
}

const HASH_QUEUE: usize = 8;

impl HashThread {
    pub(super) fn spawn() -> Self {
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

    pub(super) fn feed(&mut self, block: Shared) {
        if let Some(tx) = &self.tx {
            // The receiver only goes away with this struct.
            let _ = tx.send(block);
        }
    }

    pub(super) fn finish(mut self) -> String {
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
    /// The slice's reread, sent the blocks its file is written from.
    reread: Option<SyncSender<ToReread>>,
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
        #[cfg(test)]
        let block = faults::bend_cipher(self.n, block);
        let block = Arc::new(block);
        if let Some(reread) = &self.reread {
            // A reread that has already failed takes no more; the slice is
            // refused when it is waited for.
            let _ = reread.send(ToReread::Data(block.clone()));
        }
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
        if let Some(reread) = self.reread.take() {
            let _ = reread.send(ToReread::End);
        }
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
        #[cfg(test)]
        if faults::losing_the_end() {
            return Ok(n);
        }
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
        // Unsealed: the reread and the writer are told nothing more, so they
        // abandon the slice, and the writer is waited for before the caller
        // removes the file.
        drop(self.reread.take());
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
    Packed(Box<Packer<AgeStream>>),
}

/// How a slice's file ends.
enum SealEnd {
    Ready(FileEnd),
    Pending(JoinHandle<FileEnd>),
}

/// A slice whose cut is all encrypted ([`SliceWriter::finish_encrypting`]),
/// its file being finished and synced and its ciphertext read back.
/// [`Sealing::wait`] gives its sizes and hashes and the synced file, once
/// what was read back is its cut. Dropped without waiting — a stage that
/// failed — it waits for its writer and removes the file, so a stage that
/// fails leaves no slice it did not record.
pub(crate) struct Sealing {
    path: PathBuf,
    plain_size: i64,
    sha256_plain: String,
    packed_size: Option<u64>,
    packing: Option<Packing>,
    end: Option<SealEnd>,
    reread: std::cell::RefCell<Rereading>,
    /// Held so that the reread's thread outlives what it is asked.
    _reader: Arc<Rereader>,
}

/// A slice's reread: going on, or ended and not yet judged.
enum Rereading {
    On(mpsc::Receiver<reread::End>),
    Ended(reread::End),
}

/// What every refusal of a slice that was read back ends with.
const NEVER_KEPT: &str =
    "A slice that does not read back as its cut is never kept; nothing was staged. Run the stage \
     again. If it fails again, do not write tapes from this machine or this build until the cause \
     is known.";

impl Sealing {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether [`Sealing::wait`] would return at once.
    pub(crate) fn is_ready(&self) -> bool {
        let written = match &self.end {
            Some(SealEnd::Pending(h)) => h.is_finished(),
            _ => true,
        };
        if !written {
            return false;
        }
        let mut reread = self.reread.borrow_mut();
        if let Rereading::On(rx) = &*reread {
            match rx.try_recv() {
                Ok(end) => *reread = Rereading::Ended(end),
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        }
        true
    }

    /// The slice's reread, waited for and judged: what came back out of its
    /// own ciphertext is its cut, to the byte count and the sha256. A panic
    /// of the reread is the caller's, the slice removed.
    fn judge_reread(&mut self) -> Result<()> {
        let on = Rereading::On(mpsc::channel().1);
        let end = match self.reread.replace(on) {
            Rereading::Ended(end) => Ok(end),
            Rereading::On(rx) => rx.recv(),
        };
        let path = self.path.display();
        let Ok(end) = end else {
            return Err(TapectlError::Other(format!(
                "staged slice {path}: its reread stopped before the slice was read back. \
                 {NEVER_KEPT}"
            )));
        };
        let end = end.unwrap_or_else(|panic| {
            let _ = fs::remove_file(&self.path);
            std::panic::resume_unwind(panic)
        });
        #[cfg(test)]
        if faults::reread_off() {
            return Ok(());
        }
        let why = match end {
            Ok(got) => {
                let opened = self.packed_size.unwrap_or(self.plain_size as u64);
                if got.len as i64 == self.plain_size
                    && got.sha256 == self.sha256_plain
                    && got.opened == opened
                {
                    return Ok(());
                }
                let gives = match self.packing {
                    None => "it gives".to_string(),
                    Some(p) => format!(
                        "its {} frame (level {}, {} bytes, {opened} when it was packed) decodes to",
                        p.algorithm.name(),
                        p.level,
                        got.opened
                    ),
                };
                format!(
                    "read back through its own encryption, {gives} {} bytes of sha256 {}, and its \
                     cut was {} bytes of sha256 {}.",
                    got.len, got.sha256, self.plain_size, self.sha256_plain
                )
            }
            Err(reread::Stop::Frame(e)) => {
                let p = self.packing.map_or("packed", |p| p.algorithm.name());
                format!("read back through its own encryption, its {p} frame does not decode: {e}.")
            }
            Err(reread::Stop::Age(e)) => format!("its ciphertext does not decrypt: {e}."),
            Err(reread::Stop::Header(HeaderFault::Stanzas { found, recipients })) => {
                format!("its header holds {found} recipient stanzas for {recipients} recipients.")
            }
            Err(reread::Stop::Header(HeaderFault::NotOpenedBy { alias, file })) => format!(
                "the key file {file} holds the secret of \"{alias}\", and does not open what was \
                 sealed to it."
            ),
            Err(reread::Stop::Abandoned) => {
                "its reread stopped before the slice was whole.".to_string()
            }
        };
        Err(TapectlError::Other(format!(
            "staged slice {path}: {why} {NEVER_KEPT}"
        )))
    }

    /// Wait for the slice's file to be written and synced, and for the slice
    /// to be read back: its sizes and hashes, and the file. A slice whose
    /// file could not be finished, or that does not read back as its cut, is
    /// removed; the file's own failure is the one named.
    pub(crate) fn wait(mut self) -> Result<(EncryptedSliceInfo, fs::File)> {
        let end = match self.end.take().expect("a slice is waited for once") {
            SealEnd::Ready(end) => end,
            SealEnd::Pending(h) => join_file(h),
        };
        match end {
            Ok(Sealed { file, len, sha256 }) => {
                if let Err(e) = self.judge_reread() {
                    let _ = fs::remove_file(&self.path);
                    return Err(e);
                }
                Ok((
                    EncryptedSliceInfo {
                        plain_size: self.plain_size,
                        sha256_plain: std::mem::take(&mut self.sha256_plain),
                        encrypted_size: len as i64,
                        sha256_encrypted: sha256,
                        packed_size: self.packed_size,
                    },
                    file,
                ))
            }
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
/// the slice's sizes and hashes. Its ciphertext is read back as it is
/// written, and a slice that does not come back as its cut is refused
/// (`staging::reread`; a packed one's frame decoded, D15). A writer dropped
/// without finishing, or whose finish fails,
/// removes its file, so a stage that fails partway leaves no half-written
/// `.age` behind.
pub(crate) struct SliceWriter {
    path: PathBuf,
    /// The slice's number (a test's faults are set by it).
    #[cfg_attr(not(test), allow(dead_code))]
    n: u64,
    body: Option<Body>,
    packing: Option<Packing>,
    plain: Option<HashThread>,
    plain_len: u64,
    reread: Option<mpsc::Receiver<reread::End>>,
    reader: Arc<Rereader>,
}

/// A slice about to be written: its name and number, what it is sealed and
/// packed with, and who reads it back.
struct Slice {
    path: PathBuf,
    n: u64,
    encryptor: age::Encryptor,
    key: NotedKey,
    recipients: usize,
    packing: Option<Packing>,
    reread: Arc<Rereader>,
}

impl SliceWriter {
    /// A slice whose ciphertext goes to `file`, already open, written on the
    /// calling thread.
    fn over(slice: Slice, file: fs::File) -> Result<Self> {
        let sink = CipherSink {
            n: slice.n,
            block: None,
            budget: None,
            reread: None,
            out: CipherOut::Inline {
                file,
                hasher: HashThread::spawn(),
                len: 0,
            },
        };
        Self::around(slice, sink)
    }

    /// As [`SliceWriter::over`], the ciphertext written and synced on a
    /// thread of its own, holding at most `budget`'s bytes (#601).
    fn over_threaded(slice: Slice, file: fs::File, budget: &Budget) -> Result<Self> {
        let (path, n) = (slice.path.clone(), slice.n);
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
            reread: None,
            out: CipherOut::Thread {
                tx: Some(tx),
                handle: Some(handle),
            },
        };
        Self::around(slice, sink)
    }

    fn around(slice: Slice, mut sink: CipherSink) -> Result<Self> {
        let Slice {
            path,
            n,
            encryptor,
            key,
            recipients,
            packing,
            reread: reader,
        } = slice;
        let reread = match reader.begin(key, recipients, packing, n) {
            Ok((tx, end)) => {
                sink.reread = Some(tx);
                end
            }
            Err(e) => {
                drop(sink);
                let _ = fs::remove_file(&path);
                return Err(slice_io_error(&path, e));
            }
        };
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
                Ok(packer) => Body::Packed(Box::new(packer)),
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    return Err(slice_io_error(&path, e));
                }
            },
        };
        Ok(SliceWriter {
            path,
            n,
            body: Some(body),
            packing,
            plain: Some(HashThread::spawn()),
            plain_len: 0,
            reread: Some(reread),
            reader,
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
            Body::Plain(stream) => stream.write_all(&sealed_bytes(self.n, &block.bytes)),
            Body::Packed(packer) => {
                packer.write_all(&packer_bytes(&sealed_bytes(self.n, &block.bytes)))
            }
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

    /// Finish the slice's frame and age stream; the file is finished and
    /// synced and the slice read back by the time [`Sealing::wait`] returns:
    /// here, or on their own threads when the file has a writer (#601).
    pub(crate) fn finish_encrypting(mut self) -> Result<Sealing> {
        let body = self.body.take().expect("a SliceWriter finishes once");
        let plain = self.plain.take().expect("a SliceWriter finishes once");
        let reread = self.reread.take().expect("a SliceWriter finishes once");
        let finished = (|| {
            let (stream, packed_size) = match body {
                Body::Plain(stream) => (stream, None),
                Body::Packed(packer) => {
                    let (stream, packed) =
                        packer.finish().map_err(|e| slice_io_error(&self.path, e))?;
                    (stream, Some(packed))
                }
            };
            #[cfg(test)]
            let _lost = faults::lose_the_end(self.n);
            let sink = stream.finish().map_err(|e| slice_io_error(&self.path, e))?;
            let end = sink.seal(&self.path)?;
            let mut reread = Rereading::On(reread);
            if let (SealEnd::Ready(_), Rereading::On(rx)) = (&end, &reread) {
                if let Ok(ended) = rx.recv() {
                    reread = Rereading::Ended(ended);
                }
            }
            Ok(Sealing {
                path: self.path.clone(),
                plain_size: self.plain_len as i64,
                sha256_plain: plain.finish(),
                packed_size,
                packing: self.packing,
                end: Some(end),
                reread: std::cell::RefCell::new(reread),
                _reader: self.reader.clone(),
            })
        })();
        if finished.is_err() {
            let _ = fs::remove_file(&self.path);
        }
        finished
    }
}

/// The bytes a slice is packed and sealed from: the cut's own, or in a test
/// the bent copy `faults` asks for (never the cut's own hash).
fn sealed_bytes(n: u64, bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(test)]
    if faults::bends_the_cut_at() == Some(n) && !bytes.is_empty() {
        let mut bent = bytes.to_vec();
        bent[0] ^= 1;
        return std::borrow::Cow::Owned(bent);
    }
    let _ = n;
    std::borrow::Cow::Borrowed(bytes)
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
            Some(Body::Packed(p)) => p.flush().map_err(|e| slice_write_error(&self.path, e)),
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
        /// The slice whose cut has a bit changed after it is hashed and
        /// before it is packed or sealed.
        pub(crate) bend_cut_at: Option<u64>,
        /// The slice whose ciphertext has a bit changed before it is
        /// written, hashed or read back.
        pub(crate) bend_cipher_at: Option<u64>,
        /// The slice whose age stream loses its end, as if it were never
        /// finished.
        pub(crate) lose_end_at: Option<u64>,
        /// The slice whose header holds its first recipient's stanza twice.
        pub(crate) double_stanza_at: Option<u64>,
        /// The slice whose reread panics.
        pub(crate) reread_panic_at: Option<u64>,
        /// Every slice is kept, whatever its reread says: the positive
        /// control of the faults above.
        pub(crate) reread_off: bool,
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

    pub(crate) fn bends_the_cut_at() -> Option<u64> {
        get().bend_cut_at
    }

    pub(crate) fn doubles_a_stanza_at() -> Option<u64> {
        get().double_stanza_at
    }

    pub(crate) fn reread_panics_at() -> Option<u64> {
        get().reread_panic_at
    }

    pub(crate) fn reread_off() -> bool {
        get().reread_off
    }

    /// Slice `n`'s next ciphertext, its last bit changed when
    /// [`Faults::bend_cipher_at`] names it.
    pub(super) fn bend_cipher(n: u64, mut block: super::Block) -> super::Block {
        if get().bend_cipher_at == Some(n) {
            if let Some(last) = block.bytes.last_mut() {
                *last ^= 1;
            }
        }
        block
    }

    thread_local! {
        static LOSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// While it lives, what this thread's slices seal reaches nothing.
    pub(super) struct Lost;

    impl Drop for Lost {
        fn drop(&mut self) {
            LOSING.with(|l| l.set(false));
        }
    }

    /// The end of slice `n`'s age stream, lost when
    /// [`Faults::lose_end_at`] names it.
    pub(super) fn lose_the_end(n: u64) -> Lost {
        LOSING.with(|l| l.set(get().lose_end_at == Some(n)));
        Lost
    }

    pub(super) fn losing_the_end() -> bool {
        LOSING.with(|l| l.get())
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

    /// Slice 1 at `path`, its file not yet made.
    fn slice_at(path: &Path, recipients: &[String]) -> Slice {
        let (encryptor, key) = build_noting_encryptor(recipients).unwrap();
        Slice {
            path: path.to_path_buf(),
            n: 1,
            encryptor,
            key,
            recipients: recipients.len(),
            packing: None,
            reread: Arc::new(Rereader::new(Vec::new())),
        }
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
        let mut w = SliceWriter::over(slice_at(&path, &recipients), full).unwrap();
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
        let mut w = SliceWriter::over(slice_at(&path, &recipients), full).unwrap();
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

    use super::faults::Faults;

    const PACKINGS: [Option<pack::Algorithm>; 4] = [
        None,
        Some(pack::Algorithm::Gzip),
        Some(pack::Algorithm::Xz),
        Some(pack::Algorithm::Zstd),
    ];

    /// Bytes that no algorithm shrinks to nothing.
    fn cut_of(len: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// `cut` staged as slice 1 under `faults`, its file written on the
    /// calling thread or on its own: how it ended, and what is left. The
    /// budget is whole after it, however it ended.
    fn stage_one(
        cut: &[u8],
        algorithm: Option<pack::Algorithm>,
        threaded: bool,
        held: Vec<HeldKey>,
        recipients: &[String],
        faults: Faults,
    ) -> (Result<EncryptedSliceInfo>, Option<Vec<u8>>) {
        let tmp = tempfile::tempdir().unwrap();
        let mut dir = StagingDir::prepare(tmp.path()).unwrap().opened_by(held);
        let budget = Budget::new(CIPHER_BUDGET);
        if threaded {
            dir = dir.threaded(budget.clone());
        }
        let packing = algorithm.map(|algorithm| Packing {
            algorithm,
            level: algorithm.default_level(),
        });
        super::faults::set(faults);
        let ended = (|| {
            let mut w = dir.create_slice("abc_v1_s1", 1, recipients, packing)?;
            for piece in cut.chunks(BLOCK_BYTES) {
                w.write_all(piece)?;
            }
            w.finish()
        })();
        super::faults::set(Faults::default());
        drop(dir);
        assert!(budget.is_whole(CIPHER_BUDGET), "no credit outlives a slice");
        (ended, fs::read(tmp.path().join("abc_v1_s1.1.tar.age")).ok())
    }

    /// The slice as age reads it, nothing of tapectl's in between, and the
    /// cut its frame decodes to.
    fn stock_read(
        cipher: &[u8],
        id: &age::pq::Identity,
        algorithm: Option<pack::Algorithm>,
    ) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        age::Decryptor::new(cipher)
            .map_err(io::Error::other)?
            .decrypt(std::iter::once(id as &dyn age::Identity))
            .map_err(io::Error::other)?
            .read_to_end(&mut out)?;
        match algorithm {
            None => Ok(out),
            Some(a) => {
                let mut check = pack::Check::new(a, Vec::new())?;
                check.write_all(&out)?;
                check.finish()
            }
        }
    }

    /// A slice that would not read back as its cut is refused, whichever way
    /// it was sealed wrong: a bit of the cut changed between its hash and the
    /// cipher, the age stream's end lost, a bit of the ciphertext changed
    /// before it was written. Nothing is left of it.
    ///
    /// The positive control, on the same faults: with the reread told to
    /// keep everything, each stages well, and the slice it leaves, read by
    /// age alone, does not decrypt, or decrypts to other bytes than its cut.
    #[test]
    fn a_slice_sealed_wrong_is_never_kept() {
        let (id, recipients) = recipient();
        let cut = cut_of(300_000);
        type Arm = fn(&mut Faults);
        // What is said, whether age alone opens the slice, and the fault. A
        // cut changed before the cipher is sealed as it then is: age opens
        // it, and what comes out is not the cut.
        let faults: [(&str, bool, Arm); 3] = [
            ("its cut was 300000 bytes", true, |f| {
                f.bend_cut_at = Some(1)
            }),
            ("does not decrypt", false, |f| f.lose_end_at = Some(1)),
            ("does not decrypt", false, |f| f.bend_cipher_at = Some(1)),
        ];
        for algorithm in PACKINGS {
            for threaded in [false, true] {
                // Sound, it is kept, and reads as its cut.
                let (ended, left) = stage_one(
                    &cut,
                    algorithm,
                    threaded,
                    Vec::new(),
                    &recipients,
                    Faults::default(),
                );
                let info = ended.unwrap();
                assert_eq!(info.plain_size, cut.len() as i64);
                assert_eq!(stock_read(&left.unwrap(), &id, algorithm).unwrap(), cut);

                for (i, (says, opens, arm)) in faults.iter().enumerate() {
                    let at = format!("fault {i}, {algorithm:?}, threaded {threaded}");
                    let mut f = Faults::default();
                    arm(&mut f);
                    let (ended, left) = stage_one(
                        &cut,
                        algorithm,
                        threaded,
                        Vec::new(),
                        &recipients,
                        f.clone(),
                    );
                    let e = ended.err().expect(&at).to_string();
                    assert!(
                        e.starts_with("staged slice ")
                            && e.contains("abc_v1_s1.1.tar.age")
                            && e.contains(says)
                            && e.contains("nothing was staged")
                            && !e.contains("  "),
                        "{at}: {e}"
                    );
                    assert!(left.is_none(), "{at}: the slice is removed");

                    f.reread_off = true;
                    let (ended, left) =
                        stage_one(&cut, algorithm, threaded, Vec::new(), &recipients, f);
                    ended.unwrap_or_else(|e| panic!("{at}: the control stages: {e}"));
                    let left = left.expect("the control's slice is there");
                    let read = stock_read(&left, &id, algorithm);
                    assert_eq!(read.is_ok(), *opens, "{at}: {:?}", read.err());
                    if let Ok(read) = read {
                        assert_eq!(read.len(), cut.len(), "{at}");
                        assert_ne!(read, cut, "{at}: the fault reached the slice");
                    }
                }
            }
        }
    }

    /// A slice far past the ciphertext budget whose first block is already
    /// wrong ends, on threads too: the failed reread gives its blocks back
    /// and takes no more.
    #[test]
    fn a_reread_that_fails_early_never_holds_the_stage() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (_, recipients) = recipient();
            let cut = cut_of(3 * CIPHER_BUDGET as usize);
            for threaded in [false, true] {
                let (ended, left) = stage_one(
                    &cut,
                    None,
                    threaded,
                    Vec::new(),
                    &recipients,
                    Faults {
                        bend_cipher_at: Some(1),
                        ..Faults::default()
                    },
                );
                let _ = tx.send((ended.map(|_| ()).map_err(|e| e.to_string()), left));
            }
        });
        for _ in 0..2 {
            let (ended, left) = rx
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("the slice ended");
            assert!(ended.unwrap_err().contains("does not decrypt"));
            assert!(left.is_none());
        }
    }

    /// A panic of the reread is the stage's, with its own payload, and
    /// leaves no slice.
    #[test]
    fn a_reread_that_panics_is_the_stages_panic() {
        let (_, recipients) = recipient();
        for threaded in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let mut dir = StagingDir::prepare(tmp.path()).unwrap();
            if threaded {
                dir = dir.threaded(Budget::new(CIPHER_BUDGET));
            }
            super::faults::set(Faults {
                reread_panic_at: Some(1),
                ..Faults::default()
            });
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut w = dir.create_slice("abc_v1_s1", 1, &recipients, None).unwrap();
                w.write_all(b"a cut").unwrap();
                w.finish().map(|_| ())
            }));
            super::faults::set(Faults::default());
            let payload = ran.expect_err("the panic is the caller's");
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"injected panic as a slice is read back")
            );
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        }
    }

    /// The header is proved too: a stanza too many, and a secret of this
    /// host that does not open it, are refused by name; the secrets that do
    /// open it change nothing of the slice.
    #[test]
    fn a_header_that_is_not_the_recipients_is_refused() {
        let held = |alias: &str, id: &age::pq::Identity| HeldKey {
            alias: alias.into(),
            file: format!("keys/{alias}.age.key"),
            public_key: id.to_public().to_string(),
            identity: id.clone().into(),
        };
        let (a, mut recipients) = recipient();
        let (b, more) = recipient();
        recipients.extend(more);
        let (stranger, _) = recipient();
        for threaded in [false, true] {
            let run = |held: Vec<HeldKey>, faults: Faults| {
                stage_one(b"a cut", None, threaded, held, &recipients, faults)
            };
            let both = vec![held("a-key", &a), held("b-key", &b)];
            let (ended, left) = run(both.clone(), Faults::default());
            ended.unwrap();
            assert_eq!(stock_read(&left.unwrap(), &b, None).unwrap(), b"a cut");

            let doubled = Faults {
                double_stanza_at: Some(1),
                ..Faults::default()
            };
            let (ended, left) = run(both, doubled);
            let e = ended.err().unwrap().to_string();
            assert!(
                e.contains("3 recipient stanzas for 2 recipients") && left.is_none(),
                "{e}"
            );

            let wrong = vec![held("a-key", &a), held("b-key", &stranger)];
            let (ended, left) = run(wrong, Faults::default());
            let e = ended.err().unwrap().to_string();
            assert!(
                e.contains("keys/b-key.age.key") && !e.contains("a-key") && left.is_none(),
                "{e}"
            );
        }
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
