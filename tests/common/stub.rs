//! An executable script a test runs in place of a tool.
//!
//! A suite takes it with `#[path = "common/stub.rs"] mod stub;`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `script`, its `#!` line included, to `path`, mode 0755.
///
/// A child process writes it, so this process never has the file open for
/// writing. Tests run on threads: with `std::fs::write`, a test that starts a
/// child at that moment hands it the open file until the child's `exec`, and
/// running the script meanwhile fails with ETXTBSY ("Text file busy").
pub fn executable(path: &Path, script: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start sh");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "write {}", path.display());
}
