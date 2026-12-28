//! Printing that survives a closed pipe (issue #404's follow-up).
//!
//! `std`'s `println!`/`eprintln!` panic when the write fails, and a write to
//! a pipe whose reader has gone fails with `EPIPE` (Rust ignores `SIGPIPE`,
//! so the write returns the error instead of killing the process). Two ways
//! that reached an operator:
//!
//! - `tapectl catalog list | head` — `head` exits after ten lines and the next
//!   `println!` panicked with exit 101.
//! - A script (first-run.sh, until 2.6.0) ran a write as `run … | tee`. A Ctrl-C kills `tee`, the
//!   write stops cleanly at its next safe point (or even finishes), and its
//!   final line panicked — exit 101, which the script read as "did not seal"
//!   when the catalog had recorded the seal.
//!
//! So every `println!`, `print!`, `eprintln!` and `eprint!` in this crate and
//! in the binary goes through [`stdout`] / [`stderr`] here instead: a write
//! the reader is no longer there for is dropped, and the command goes on to
//! finish and exit with its real status. A terminal that hung up (an ssh
//! session dropped) answers EIO, not EPIPE, and has no reader either: on a
//! terminal stdout that is dropped too. Every stderr write error is dropped:
//! stderr is diagnostic and the session log carries its lines, and a panic
//! there turned a run's real exit code into 101 (review 15, X2-1/X3-1). Any
//! OTHER stdout write error still panics, exactly as `std` does — a full disk
//! under `> file` is not something to hide.
//!
//! The macros are `macro_rules!` shadows of `std`'s, defined in `lib.rs`
//! before every module (and at the top of `main.rs`), so the 600-odd call
//! sites need no change and a new one gets the same treatment without anyone
//! remembering to. Under `cfg(test)` they defer to `std`'s own, so the test
//! harness still captures a lib test's output; the behaviour itself is
//! pinned through the real binary (`tests/cli_smoke.rs`,
//! `a_closed_stdout_pipe_does_not_panic` and its stderr twin).

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;

/// `print!`/`println!`: `args` (and a newline when `newline`) to stdout, a
/// closed pipe ignored.
pub fn stdout(args: fmt::Arguments<'_>, newline: bool) {
    let terminal = stdout_is_terminal();
    let mut out = io::stdout().lock();
    finish("stdout", write(&mut out, args, newline), terminal);
}

/// Whether stdout is a terminal, decided once, before the first write
/// (`main` asks at start; the first print asks otherwise) and kept for the
/// process (review 15 delta w2-core-1). Asked again after a hangup, the
/// answer would be no: a hung-up tty answers TCGETS with EIO, so isatty()
/// is false just when the EIO it explains has to be forgiven.
pub fn stdout_is_terminal() -> bool {
    static STDOUT_TERMINAL: OnceLock<bool> = OnceLock::new();
    decided_once(&STDOUT_TERMINAL, || io::stdout().is_terminal())
}

/// `cell`'s answer, `probe` asked only the first time.
fn decided_once(cell: &OnceLock<bool>, probe: impl FnOnce() -> bool) -> bool {
    *cell.get_or_init(probe)
}

/// `eprint!`/`eprintln!`: the same, to stderr, where EVERY write error is
/// dropped ([`finish_stderr`]).
pub fn stderr(args: fmt::Arguments<'_>, newline: bool) {
    let mut err = io::stderr().lock();
    finish_stderr(write(&mut err, args, newline));
}

/// Bytes rendered whole by another library to stdout, a closed pipe ignored
/// (ADR-0012 item 220). `clap_complete` `expect`s each of its own writes, so
/// handing it stdout made `tapectl completions zsh | head -3` panic (exit
/// 101) once `head` had gone; the script is generated into memory and
/// written here instead.
pub fn stdout_bytes(bytes: &[u8]) {
    let terminal = stdout_is_terminal();
    let mut out = io::stdout().lock();
    finish("stdout", write_all_flushed(&mut out, bytes), terminal);
}

fn write_all_flushed(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    w.write_all(bytes)?;
    w.flush()
}

fn write(w: &mut impl Write, args: fmt::Arguments<'_>, newline: bool) -> io::Result<()> {
    w.write_fmt(args)?;
    if newline {
        w.write_all(b"\n")?;
    }
    Ok(())
}

/// `terminal`: whether the stream is a terminal, whose EIO after a hangup
/// means its reader has gone ([`reader_gone`]).
fn finish(stream: &str, r: io::Result<()>, terminal: bool) {
    match r {
        Ok(()) => {}
        Err(e) if reader_gone(&e, terminal) => {}
        // `std`'s own message, so nothing else about a real failure changes.
        Err(e) => panic!("failed printing to {stream}: {e}"),
    }
}

/// stderr's end of a write: any error dropped. stderr carries diagnostics
/// only, each line also in the session log; a panic here would end the run
/// with 101 instead of its real code (review 15, X2-1/X3-1).
fn finish_stderr(r: io::Result<()>) {
    let _ = r;
}

/// Whether `e` says the reader of a pipe has gone.
pub fn is_closed_pipe(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::BrokenPipe
}

/// Whether `e` says nobody reads the stream any more: a closed pipe, or EIO
/// on a terminal (the kernel's answer to a write after the terminal hung
/// up). EIO on a file is a failing disk, and is not forgiven.
fn reader_gone(e: &io::Error, terminal: bool) -> bool {
    is_closed_pipe(e) || (terminal && e.raw_os_error() == Some(nix::errno::Errno::EIO as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer whose reader has gone.
    struct ClosedPipe;
    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer on a full disk.
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(28))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A terminal that hung up: the kernel answers every write with EIO.
    struct HungUp;
    impl Write for HungUp {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(nix::errno::Errno::EIO as i32))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_dropped() {
        finish(
            "stdout",
            write(&mut ClosedPipe, format_args!("x {}", 1), true),
            false,
        );
    }

    #[test]
    fn bytes_to_a_closed_pipe_are_dropped() {
        finish(
            "stdout",
            write_all_flushed(&mut ClosedPipe, b"#compdef x\n"),
            false,
        );
    }

    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn bytes_to_a_full_disk_still_panic() {
        finish(
            "stdout",
            write_all_flushed(&mut Full, b"#compdef x\n"),
            false,
        );
    }

    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn any_other_write_error_still_panics() {
        finish("stdout", write(&mut Full, format_args!("x"), true), true);
    }

    /// Review 15 X3-1: a hung-up terminal on stdout has no reader, like a
    /// closed pipe.
    #[test]
    fn eio_on_a_terminal_stdout_is_dropped() {
        finish("stdout", write(&mut HungUp, format_args!("x"), true), true);
    }

    /// Review 15 delta w2-core-1: whether stdout is a terminal is decided
    /// once, before any write. A tty that has hung up answers isatty() with
    /// no, so a second asking after the hangup would refuse to forgive the
    /// very EIO the hangup causes; the first answer stands.
    #[test]
    fn whether_stdout_is_a_terminal_is_decided_once() {
        let cell = OnceLock::new();
        assert!(decided_once(&cell, || true), "the first answer");
        let terminal = decided_once(&cell, || panic!("asked again after the hangup"));
        assert!(terminal, "kept for the process");
        finish(
            "stdout",
            write(&mut HungUp, format_args!("x"), true),
            terminal,
        );
        // Control: a stream first found not to be a terminal stays so.
        let file = OnceLock::new();
        assert!(!decided_once(&file, || false));
        assert!(!decided_once(&file, || true));
    }

    /// The control: EIO on a stdout that is a file is a failing disk.
    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn eio_on_a_file_stdout_still_panics() {
        finish("stdout", write(&mut HungUp, format_args!("x"), true), false);
    }

    /// Review 15 X2-1/X3-1: no stderr write error panics, a hung-up
    /// terminal's and a full disk's alike.
    #[test]
    fn every_stderr_write_error_is_dropped() {
        finish_stderr(write(&mut HungUp, format_args!("x"), true));
        finish_stderr(write(&mut Full, format_args!("x"), true));
    }

    #[test]
    fn the_newline_follows_the_text() {
        let mut buf = Vec::new();
        write(&mut buf, format_args!("a{}", "b"), true).unwrap();
        write(&mut buf, format_args!("c"), false).unwrap();
        assert_eq!(buf, b"ab\nc");
    }
}
