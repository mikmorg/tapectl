//! The files `scripts/lifecycle-suite.sh` says its rehearsal needs.
//!
//! A suite takes it with `#[path = "common/suite_files.rs"] mod suite_files;`.

use std::collections::BTreeSet;
use std::path::Path;

/// The list under "Files" in the suite's header, each relative to its folder.
pub fn stated() -> BTreeSet<String> {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/lifecycle-suite.sh");
    let text = std::fs::read_to_string(suite).unwrap();
    let files: BTreeSet<String> = text
        .lines()
        .skip_while(|l| !l.starts_with("# Files, laid out as here"))
        .take_while(|l| *l != "#")
        .filter_map(|l| l.strip_prefix("#   "))
        .map(str::to_owned)
        .collect();
    assert!(files.contains("lifecycle-suite.sh"), "{files:?}");
    files
}
