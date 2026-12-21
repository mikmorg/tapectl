//! Regenerate the committed man pages under `docs/man/`.
//!
//! Run with:
//!
//!     cargo run --example gen_man
//!
//! This rebuilds `docs/man/tapectl.1` from the top-level `Cli` definition
//! plus one page per subcommand **at every depth** — `tapectl-unit.1`,
//! `tapectl-unit-status.1`, and so on. Running it without arguments is
//! idempotent — the only diff between runs should be the embedded
//! version/date, which clap_mangen pulls from `Cargo.toml`.
//!
//! Recursion matters (issue #88): this used to walk only the first level,
//! so a page like `tapectl-unit.1` listed `status` and `mark-tape-only` by
//! name and one-line summary while documenting **none of their flags**
//! anywhere — `grep -c force docs/man/tapectl-unit.1` returned 0 despite
//! `mark-tape-only --force` being long-standing. Those are precisely the
//! flags an operator consults a manual for, since they gate destructive
//! actions.
//!
//! It also silently weakened the drift check: while nested flags were never
//! emitted, a nested flag change could not produce drift — the check could
//! not fail for the thing it exists to catch, which is worse than not
//! having it. The check is `tests/man_fresh.rs` now (review 15 PR3-8),
//! exact, in plain `cargo test`; the rendering is `man/render.rs`, which
//! both include.
//!
//! Committing the output keeps the pages visible without forcing users to
//! have `clap_mangen` to read them.

#[path = "man/render.rs"]
mod render;

use std::fs;
use std::path::PathBuf;

use clap::CommandFactory;
use tapectl::cli::Cli;

fn main() -> std::io::Result<()> {
    let out_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/man");
    fs::create_dir_all(&out_dir)?;

    // `Cli`'s clap version is the BUILD identity (`build_info::VERSION`:
    // package version, commit hash, build day — ADR-0012, 2026-09-24
    // amendment). A man page documents the release, not one commit, and
    // `tests/man_fresh.rs` holds the committed pages to this rendering —
    // with the hash in the `.TH` header it would fail on every commit
    // forever. So the pages render with the package version alone.
    let mut cmd = Cli::command().version(tapectl::build_info::PKG_VERSION);
    cmd.build();

    for (name, page) in render::render_all(&cmd)? {
        let path = out_dir.join(name);
        fs::write(&path, page)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
