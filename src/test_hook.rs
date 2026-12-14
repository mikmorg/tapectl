//! Test hooks read from the environment: the one reader (A13, ADR-0012
//! item 347 Q27).
//!
//! A test hook is a `TAPECTL_TEST_*` variable that changes what a command
//! does, so a test (or the mhvtl gate) can drive the real binary into a
//! state no healthy run reaches. Every one is read here, through [`read`],
//! and a hook that is set never acts in silence: a stray export on a real
//! host (copied from a test log, say) is said, once a process, on stderr and
//! in the session log ([`crate::progress::say`]), naming the variable and
//! its value.
//!
//! Four hooks already say far more, in their own words, at the moment they
//! act — [`ANNOUNCED_BY_THEIR_READER`] — and are not said twice: the early
//! warning and the LBP corrupt block (`store::TapeStore::open`, before the
//! first byte), and the two park hooks (`session::run_entries`,
//! `write::finish_session`, as they park).
//!
//! `TAPECTL_TEST_PENDING_MIGRATION` stays a debug build's only: its reader
//! (`db::pending_test_migration`) asks only under `debug_assertions`, so a
//! release build neither reads nor says it.
//!
//! Reading the environment is a boundary function ([`read`]); everything it
//! decides is [`read_with`], which takes the lookup, so no test ever sets a
//! process-wide variable (#113).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::Mutex;

/// The hooks whose readers announce them, in their own words, when they act
/// — so [`read`] does not say them again.
pub const ANNOUNCED_BY_THEIR_READER: &[&str] = &[
    "TAPECTL_TEST_EARLY_WARNING_AT",
    "TAPECTL_TEST_LBP_CORRUPT_BLOCK",
    "TAPECTL_TEST_PAUSE_AFTER_PLAN",
    "TAPECTL_TEST_PAUSE_AFTER_SEAL",
];

/// The hooks this process has said already.
static SAID: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

/// Test hook `name` from the environment, `None` when unset. A hook that is
/// set is said once a process, on stderr and in the session log, unless its
/// reader announces it ([`ANNOUNCED_BY_THEIR_READER`]).
pub fn read(name: &'static str) -> Option<OsString> {
    read_with(name, |k| std::env::var_os(k))
}

/// [`read`] over the lookup `env`.
pub fn read_with(
    name: &'static str,
    env: impl FnOnce(&str) -> Option<OsString>,
) -> Option<OsString> {
    let value = env(name)?;
    if !ANNOUNCED_BY_THEIR_READER.contains(&name) && first_time(name) {
        crate::progress::say(&announcement(name, &value.to_string_lossy()));
    }
    Some(value)
}

/// Whether `name` has not been said yet in this process; marks it said.
fn first_time(name: &'static str) -> bool {
    SAID.lock()
        .map(|mut said| said.insert(name))
        .unwrap_or(true)
}

/// The line a set hook is said with.
pub fn announcement(name: &str, value: &str) -> String {
    format!(
        "warning: the test hook {name} is set (to {value:?}): it changes what this command \
         does, for a test. Never set it on a real host; unset it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::heard;

    /// A set hook is said once on stderr and once in the session log, and
    /// only the first time it is read in a process; an unset one is not
    /// said, and reads `None`. A hook whose reader announces it is not
    /// said here. The hook names are this test's own, so no other test's
    /// first read is taken.
    #[test]
    fn a13_a_set_hook_is_said_once_on_stderr_and_in_the_log() {
        let (got, heard) = heard::during(|| {
            let first = read_with("TAPECTL_TEST_A13_PROBE", |_| Some("yes".into()));
            let again = read_with("TAPECTL_TEST_A13_PROBE", |_| Some("yes".into()));
            let unset = read_with("TAPECTL_TEST_A13_UNSET", |_| None);
            (first, again, unset)
        });
        assert_eq!(got.0.as_deref(), Some(std::ffi::OsStr::new("yes")));
        assert_eq!(got.1.as_deref(), Some(std::ffi::OsStr::new("yes")));
        assert_eq!(got.2, None);
        assert_eq!(
            heard.count("the test hook TAPECTL_TEST_A13_PROBE is set"),
            (1, 1),
            "{:?}",
            heard.stderr
        );
        assert_eq!(heard.count("TAPECTL_TEST_A13_UNSET"), (0, 0));

        let ((), heard) = heard::during(|| {
            for name in ANNOUNCED_BY_THEIR_READER {
                read_with(name, |_| Some("1".into()));
            }
        });
        assert_eq!(heard.count("the test hook"), (0, 0), "{:?}", heard.stderr);
    }

    /// Every `TAPECTL_TEST_*` hook in the library is read through [`read`]:
    /// no other line of source reads the environment for one (a hook's name
    /// or its constant carries `TEST_`). Positive control: the scan finds
    /// this module's own read.
    #[test]
    fn a13_every_test_hook_is_read_through_this_module() {
        let mut offenders = Vec::new();
        let mut seen_here = false;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                for line in src.lines() {
                    let reads_env = line.contains("env::var(") || line.contains("env::var_os(");
                    if !reads_env {
                        continue;
                    }
                    if path.ends_with("test_hook.rs") {
                        seen_here = true;
                        continue;
                    }
                    if line.contains("TEST_") {
                        offenders.push(format!("{}: {}", path.display(), line.trim()));
                    }
                }
            }
        }
        assert!(seen_here, "positive control: this module's read is found");
        assert!(offenders.is_empty(), "{offenders:#?}");
    }
}
