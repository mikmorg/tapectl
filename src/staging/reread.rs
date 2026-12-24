//! Every slice is read back as it is staged, always, before it is kept: its
//! ciphertext is decrypted, decoded when it is packed, and hashed, in memory,
//! and must be the cut the slice was made from.
//!
//! Without this a slice that was sealed wrong (a bit changed in memory
//! before the cipher, a stream cut short, a fault in the age library) would
//! be the same bad slice on every copy, and every verify would pass, since
//! each compares the ciphertext alone.
//!
//! - **What is read is what is kept.** The slice's ciphertext blocks go to
//!   its file, to its hash and here, the very same blocks (`files::Shared`):
//!   no copy, and no read of the staging disk. The disk's bytes are proved at
//!   the write, which hashes each on its way to the drive.
//! - **No plaintext reaches a disk** (#370): the decrypted bytes go into a
//!   hash, [`PIECE_BYTES`] at a time, and are dropped.
//! - **One thread for a stage** ([`Rereader`]), its slices in their order,
//!   so one decoder is held at a time, as `Packing::memory` counts it: a
//!   thread for each slice in flight would hold up to eight.
//! - **It takes nothing from the budgets it frees.** The blocks it holds
//!   keep their share of the stage's ciphertext budget until they are read,
//!   so a slow reread slows the stage and never grows it; and since it waits
//!   for no budget itself, and a slice's blocks are all sent before the next
//!   slice's first, it cannot wait for a thread that waits for it.
//! - A slice whose reread fails drops its queue at once, and what is still
//!   sent to it goes nowhere: the slice is judged when it is waited for
//!   (`files::Sealing::wait`), after its file, on threads as serially.

use std::cell::Cell;
use std::io::{self, BufRead, Read, Write};
use std::rc::Rc;
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use super::files::{Block, HashThread, Shared};
use super::pack::{Check, Packing};
use crate::crypto::sealing::{HeaderFault, HeldKey, NotedKey, Opener};

/// The ciphertext blocks that may wait for the reread, as for the hashes.
const QUEUE: usize = 8;
/// The plaintext handed to the hash at a time.
const PIECE_BYTES: usize = 256 * 1024;

/// What the reread of a slice is sent.
pub(super) enum ToReread {
    /// The next ciphertext.
    Data(Shared),
    /// The slice's ciphertext is whole. A channel closed without it is an
    /// unfinished slice, abandoned.
    End,
}

/// What a slice's ciphertext gave when it was read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reread {
    pub(super) len: u64,
    pub(super) sha256: String,
    /// The decrypted bytes: the frame's when the slice is packed, else `len`.
    pub(super) opened: u64,
}

/// Why a slice could not be read back.
#[derive(Debug)]
pub(super) enum Stop {
    /// Its header is not one for the stage's recipients.
    Header(HeaderFault),
    /// age refused it; its words.
    Age(String),
    /// Its frame does not decode; the decoder's words.
    Frame(String),
    /// It was never finished.
    Abandoned,
}

/// A slice's reread, ended: or its panic.
pub(super) type End = std::thread::Result<std::result::Result<Reread, Stop>>;

/// One slice to read back.
struct Job {
    blocks: Receiver<ToReread>,
    key: NotedKey,
    recipients: usize,
    packing: Option<Packing>,
    verdict: SyncSender<End>,
    #[cfg(test)]
    panic: bool,
}

/// A stage's reread: the key files its headers are tried with, and its
/// thread, started by its first slice. Whoever holds the last of it waits
/// for the thread to end, and a slice's writer and its `Sealing` each hold
/// it, so its queue is closed by then.
pub(crate) struct Rereader {
    held: Arc<Vec<HeldKey>>,
    worker: Mutex<Option<(Sender<Job>, JoinHandle<()>)>>,
}

impl Rereader {
    pub(super) fn new(held: Vec<HeldKey>) -> Self {
        Rereader {
            held: Arc::new(held),
            worker: Mutex::new(None),
        }
    }

    /// Begin the next slice: where its ciphertext is sent, and where its end
    /// is read.
    pub(super) fn begin(
        &self,
        key: NotedKey,
        recipients: usize,
        packing: Option<Packing>,
        n: u64,
    ) -> io::Result<(SyncSender<ToReread>, Receiver<End>)> {
        #[cfg(not(test))]
        let _ = n;
        let (tx, blocks) = sync_channel(QUEUE);
        let (verdict, end) = sync_channel(1);
        let job = Job {
            blocks,
            key,
            recipients,
            packing,
            verdict,
            #[cfg(test)]
            panic: super::files::faults::reread_panics_at() == Some(n),
        };
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if worker.is_none() {
            let (jobs, queue) = mpsc::channel::<Job>();
            let held = self.held.clone();
            let handle = std::thread::Builder::new()
                .name("tapectl-reread".into())
                .spawn(move || {
                    for job in queue {
                        run(job, &held);
                    }
                })?;
            *worker = Some((jobs, handle));
        }
        let (jobs, _) = worker.as_ref().expect("started above");
        jobs.send(job)
            .map_err(|_| io::Error::other("the slices' reread stopped"))?;
        Ok((tx, end))
    }
}

impl Drop for Rereader {
    fn drop(&mut self) {
        let worker = self.worker.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some((jobs, handle)) = worker.take() {
            drop(jobs);
            let _ = handle.join();
        }
    }
}

/// Read one slice back and give its end. Every block it held is dropped
/// first, so a slice that has been waited for holds no budget here.
fn run(job: Job, held: &[HeldKey]) {
    let Job {
        blocks,
        key,
        recipients,
        packing,
        verdict,
        #[cfg(test)]
        panic,
    } = job;
    let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        #[cfg(test)]
        if panic {
            panic!("injected panic as a slice is read back");
        }
        let opener = Opener::new(&key, recipients, held);
        reread(blocks, opener, packing)
    }));
    // The slice may be gone: a stage that failed waits for none of the rest.
    let _ = verdict.send(end);
}

fn reread(
    blocks: Receiver<ToReread>,
    opener: Opener<'_>,
    packing: Option<Packing>,
) -> std::result::Result<Reread, Stop> {
    let abandoned = Rc::new(Cell::new(false));
    let source = Blocks {
        blocks,
        now: None,
        at: 0,
        ended: false,
        abandoned: abandoned.clone(),
    };
    // A source that ended with no end sent is no fault of the stream's.
    let age_says = |e: String| {
        if abandoned.get() {
            Stop::Abandoned
        } else {
            Stop::Age(e)
        }
    };
    let decryptor = age::Decryptor::new_buffered(source).map_err(|e| age_says(e.to_string()))?;
    let opened = decryptor.decrypt(std::iter::once(&opener as &dyn age::Identity));
    let mut plain = match opened {
        Ok(plain) => plain,
        Err(e) => {
            return Err(match opener.into_fault() {
                Some(fault) => Stop::Header(fault),
                None => age_says(e.to_string()),
            })
        }
    };
    let mut sink = Sink::new(packing).map_err(|e| Stop::Frame(e.to_string()))?;
    let mut buf = vec![0u8; crate::crypto::chunks::CHUNK];
    let mut opened = 0u64;
    loop {
        let n = match plain.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(age_says(e.to_string())),
        };
        opened += n as u64;
        sink.write_all(&buf[..n])
            .map_err(|e| Stop::Frame(e.to_string()))?;
    }
    let (len, sha256) = sink.finish().map_err(|e| Stop::Frame(e.to_string()))?;
    Ok(Reread {
        len,
        sha256,
        opened,
    })
}

/// A slice's ciphertext as it comes, for age to read.
struct Blocks {
    blocks: Receiver<ToReread>,
    now: Option<Shared>,
    at: usize,
    ended: bool,
    abandoned: Rc<Cell<bool>>,
}

impl BufRead for Blocks {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while !self.ended && self.now.as_ref().is_none_or(|b| self.at == b.bytes.len()) {
            // The block just read gives its budget back before the wait.
            self.now = None;
            self.at = 0;
            match self.blocks.recv() {
                Ok(ToReread::Data(block)) => self.now = Some(block),
                Ok(ToReread::End) => self.ended = true,
                Err(_) => {
                    self.abandoned.set(true);
                    return Err(io::Error::other("the slice was never finished"));
                }
            }
        }
        Ok(self.now.as_ref().map_or(&[], |b| &b.bytes[self.at..]))
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
    }
}

impl Read for Blocks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.fill_buf()?;
        let n = from.len().min(buf.len());
        buf[..n].copy_from_slice(&from[..n]);
        self.consume(n);
        Ok(n)
    }
}

/// Where the decrypted bytes go: the hash, through the decoder when the
/// slice is packed.
enum Sink {
    Plain(Hashed),
    Packed(Box<Check<Hashed>>),
}

impl Sink {
    fn new(packing: Option<Packing>) -> io::Result<Self> {
        Ok(match packing {
            None => Sink::Plain(Hashed::new()),
            Some(p) => Sink::Packed(Box::new(Check::new(p.algorithm, Hashed::new())?)),
        })
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Sink::Plain(h) => h.write_all(buf),
            Sink::Packed(c) => c.write_all(buf),
        }
    }

    fn finish(self) -> io::Result<(u64, String)> {
        Ok(match self {
            Sink::Plain(h) => h,
            Sink::Packed(c) => c.finish()?,
        }
        .finish())
    }
}

/// The bytes read back, counted and hashed on a thread of their own, never
/// held: decrypting and hashing in turn would be the slowest step of a stage.
struct Hashed {
    hash: HashThread,
    piece: Vec<u8>,
    len: u64,
}

impl Hashed {
    fn new() -> Self {
        Hashed {
            hash: HashThread::spawn(),
            piece: Vec::with_capacity(PIECE_BYTES),
            len: 0,
        }
    }

    fn send(&mut self) {
        if !self.piece.is_empty() {
            let piece = std::mem::replace(&mut self.piece, Vec::with_capacity(PIECE_BYTES));
            self.hash.feed(Block::unbudgeted(piece));
        }
    }

    fn finish(mut self) -> (u64, String) {
        self.send();
        (self.len, self.hash.finish())
    }
}

impl Write for Hashed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(PIECE_BYTES - self.piece.len());
        self.piece.extend_from_slice(&buf[..n]);
        self.len += n as u64;
        if self.piece.len() == PIECE_BYTES {
            self.send();
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
