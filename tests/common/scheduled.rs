//! What the tests of the three scheduled wrappers share: the stub `tapectl`
//! that records its words, and the check that each call carried the config.

#![allow(dead_code)]

#[path = "stub.rs"]
mod stub;

use std::path::{Path, PathBuf};

/// Where the package keeps the wrappers, in the tree.
pub const WRAPPER_DIR: &str = "packaging/tree/usr/lib/tapectl";

/// What every tapectl call of a packaged wrapper starts with.
pub const CONFIG_FLAG: &str = "--config /etc/tapectl/config.toml";

pub fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A stub `name` in `dir`: a `/bin/sh` script of `body`.
pub fn sh_stub(dir: &Path, name: &str, body: &str) {
    stub::executable(&dir.join(name), &format!("#!/bin/sh\n{body}\n"));
}

/// The first lines of a stub `tapectl`: its words are written to `calls`, and
/// the config flag is stepped over, so the rest of the stub reads the command
/// as the old stubs did.
pub fn recording(calls: &Path) -> String {
    format!(
        "echo \"$*\" >> '{}'\n[ \"$1\" = --config ] && shift 2",
        calls.display()
    )
}

/// Every call the stub `tapectl` recorded was given the system config, first;
/// returns the calls without it.
pub fn calls_with_the_config(calls: &Path) -> Vec<String> {
    std::fs::read_to_string(calls)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            l.strip_prefix(CONFIG_FLAG)
                .unwrap_or_else(|| panic!("a tapectl call without the system config: {l}"))
                .trim_start()
                .to_owned()
        })
        .collect()
}
