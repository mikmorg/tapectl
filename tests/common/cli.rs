//! The helpers the CLI suites share: the real `tapectl` binary run against a
//! throwaway home (ADR-0012 item 341, RX-7, the 2.3.0 review's I-3).
//!
//! A suite takes it with `#[path = "common/cli.rs"] mod cli;`, as the heir
//! suites take `common/heir`. It does not go through `tests/common/mod.rs`, so
//! a CLI suite does not compile the microcosm generator.
//!
//! Every spawn pins `HOME` to the test's temp dir and clears `TAPECTL_HOME`,
//! `TAPECTL_CONFIG` and `XDG_CONFIG_HOME`: a shell that exports one of them
//! cannot steer a test at another home, nor fill an exported empty folder
//! with test homes (the review's SIMPLIFY-3). Stdin is `/dev/null`, so a
//! command that would prompt is refused rather than left waiting.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// The binary, `HOME` pinned to `home` and the variables that could name
/// another home cleared. Add arguments and run it.
pub fn tapectl(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
    cmd.env("HOME", home)
        .env_remove("TAPECTL_HOME")
        .env_remove("TAPECTL_CONFIG")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::null());
    cmd
}

/// `tapectl <args>` with `HOME` at `home`; any exit.
pub fn run(home: &Path, args: &[&str]) -> Output {
    tapectl(home)
        .args(args)
        .output()
        .expect("failed to spawn tapectl binary")
}

/// [`run`], which must succeed.
pub fn ok(home: &Path, args: &[&str]) -> Output {
    let out = run(home, args);
    assert!(
        out.status.success(),
        "`tapectl {}` failed\n{}",
        args.join(" "),
        shown(&out)
    );
    out
}

/// A process's stdout, lossily.
pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A process's stderr, lossily.
pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Exit, stdout and stderr, for an assertion's message.
pub fn shown(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        stdout(out),
        stderr(out)
    )
}

/// A fresh temp `HOME` after `tapectl init <args>`.
pub fn init_home(args: &[&str]) -> TempDir {
    let home = TempDir::new().unwrap();
    let mut init = vec!["init"];
    init.extend_from_slice(args);
    ok(home.path(), &init);
    home
}

/// The catalog under `HOME` at `home`.
pub fn db_path(home: &Path) -> PathBuf {
    home.join(".tapectl").join("tapectl.db")
}

/// The catalog under `HOME` at `home`, opened as tapectl opens it.
pub fn db(home: &Path) -> rusqlite::Connection {
    tapectl::db::open(&db_path(home)).expect("open catalog")
}

/// The one integer `sql` selects.
pub fn count(conn: &rusqlite::Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}
