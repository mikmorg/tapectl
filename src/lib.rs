// Issue #404's follow-up: `println!`, `print!`, `eprintln!` and `eprint!`
// throughout this crate are these shadows of `std`'s, which drop a write to a
// pipe whose reader has gone instead of panicking (`tapectl … | head`, a
// `| tee` killed by Ctrl-C). Defined before every `mod` so their textual
// scope covers the whole crate; see `output` for why and what still panics.
// Under `cfg(test)` `std`'s own stay in force so the harness captures output.
#[cfg(not(test))]
macro_rules! println {
    () => { $crate::output::stdout(format_args!(""), true) };
    ($($arg:tt)*) => { $crate::output::stdout(format_args!($($arg)*), true) };
}
#[cfg(not(test))]
macro_rules! print {
    ($($arg:tt)*) => { $crate::output::stdout(format_args!($($arg)*), false) };
}
#[cfg(not(test))]
macro_rules! eprintln {
    () => { $crate::output::stderr(format_args!(""), true) };
    ($($arg:tt)*) => { $crate::output::stderr(format_args!($($arg)*), true) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::output::stderr(format_args!($($arg)*), false) };
}

pub mod build_info;
pub mod cli;
pub mod config;
pub mod config_edit;
pub mod crypto;
pub mod db;
pub mod destructive;
pub mod error;
pub mod host_check;
pub mod idmap;
pub mod signal;
pub mod startup;
pub mod tenant;
pub mod unit;

pub mod collection;
pub mod for_location;
pub mod location;
pub mod staging;
pub mod tape;
pub mod tar;
pub mod volume;

pub mod media;
pub mod naming;
pub mod output;
pub mod pass_count;
pub mod pipeline;
pub mod pipeline_trace;
pub mod policy;
pub mod progress;
pub mod rehearse;
pub mod render;
pub mod research;
pub mod setup;
pub mod store;
pub mod test_hook;
pub mod util;

/// The source walk every production-text source scan shares (issue #654):
/// a file's production text with every `#[cfg(test)]` module dropped,
/// mid-file included. One copy, `tests/common/source_walk.rs`, included here
/// for the in-crate scans and by `#[path]` in the tests/ scans; included
/// rather than declared by `#[path]`, so the walk never resolves a `mod x;`
/// outside `src/`. Its own tests run here, once: `source_walk_tests`,
/// declared by `#[path]` so `cargo fmt` reaches it (the walk skips a test
/// module whose file is outside `src/`).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod source_walk {
    include!("../tests/common/source_walk.rs");
}
#[cfg(test)]
#[path = "../tests/common/source_walk_tests.rs"]
mod source_walk_tests;
