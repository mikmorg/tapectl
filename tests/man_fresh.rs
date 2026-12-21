//! The committed man pages (`docs/man/`) must be exactly what `cargo run
//! --example gen_man` would write from the current clap definitions (review
//! 15 PR3-8), as `tests/cli_md_fresh.rs` holds `docs/cli/`. A CLI change
//! without a regeneration fails here, naming the page, in plain `cargo test`.

#[path = "../examples/man/render.rs"]
mod render;

use clap::CommandFactory;
use tapectl::cli::Cli;

#[test]
fn docs_man_matches_the_clap_definitions() {
    let mut cmd = Cli::command().version(tapectl::build_info::PKG_VERSION);
    cmd.build();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/man");
    let pages = render::render_all(&cmd).expect("the pages render");
    assert!(
        pages.len() > 50,
        "expected a page per command at every depth, got {}",
        pages.len()
    );
    let mut stale = Vec::new();
    for (name, want) in &pages {
        let have = std::fs::read(dir.join(name)).unwrap_or_default();
        if &have != want {
            stale.push(name.clone());
        }
    }
    // Pages for commands that no longer exist are stale too.
    let expected: std::collections::HashSet<_> = pages.iter().map(|(n, _)| n.clone()).collect();
    for entry in std::fs::read_dir(&dir).expect("docs/man exists") {
        let n = entry.unwrap().file_name().to_string_lossy().to_string();
        if n.ends_with(".1") && !expected.contains(&n) {
            stale.push(format!("{n} (no such command)"));
        }
    }
    assert!(
        stale.is_empty(),
        "docs/man is stale — run `cargo run --example gen_man`: {stale:?}"
    );
}
