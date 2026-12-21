//! The man pages' rendering, shared by `examples/gen_man.rs` (which writes
//! them) and `tests/man_fresh.rs` (which holds the committed pages to it,
//! review 15 PR3-8), as `examples/cli_md/render.rs` is for `docs/cli/`.

use clap_mangen::Man;

/// Every page, `(file name, bytes)`: `tapectl.1` from the top-level
/// command, then one page per subcommand **at every depth**
/// (`tapectl-unit.1`, `tapectl-unit-status.1`, …). `cmd` is built, with the
/// package version (see `gen_man`'s `main`).
pub fn render_all(cmd: &clap::Command) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut pages = vec![("tapectl.1".to_string(), render_page(cmd.clone(), true)?)];
    subcommand_pages(cmd, "tapectl", &mut pages)?;
    Ok(pages)
}

/// One page per subcommand of `cmd`, recursing to any depth.
///
/// `prefix` is the dash-joined ancestry (`tapectl`, then `tapectl-unit`, …)
/// so each page's header reads as its real invocation path.
fn subcommand_pages(
    cmd: &clap::Command,
    prefix: &str,
    pages: &mut Vec<(String, Vec<u8>)>,
) -> std::io::Result<()> {
    for sub in cmd.get_subcommands() {
        let name = sub.get_name();
        // Skip clap's auto-generated `help` subcommand at every level —
        // `man tapectl-unit-help` would just duplicate `-h` — and every
        // hidden command: a spelling 1.9.0 removed is a stub that only
        // refuses (ADR-0012 item 203), and has no page.
        if name == "help" || sub.is_hide_set() {
            continue;
        }

        let full = format!("{prefix}-{name}");

        // `Man::new` with the bare subcommand would title the page `status`;
        // pre-qualify so it reads `tapectl-unit-status(1)`. The leak is
        // deliberate and bounded (a generator and a test, run once), and
        // clap wants a `'static` name.
        let qualified_name: &'static str = Box::leak(full.clone().into_boxed_str());
        let qualified = sub.clone().name(qualified_name);

        pages.push((format!("{full}.1"), render_page(qualified, false)?));

        // Recurse into this subcommand's own children. Walk `sub`, not the
        // renamed clone — renaming is only for the rendered header.
        subcommand_pages(sub, &full, pages)?;
    }
    Ok(())
}

/// `Man::render`, with a command's `after_long_help` titled for what it is
/// (clap_mangen calls it EXTRA): an `Examples:` block is EXAMPLES, its lines
/// kept as typed, and the top page's `Exit status:` paragraph is EXIT
/// STATUS, followed by the CLI's one exit-code table
/// (`tapectl::error::EXIT_CODE_TABLE`, ADR-0012 item 212).
pub fn render_page(cmd: clap::Command, top: bool) -> std::io::Result<Vec<u8>> {
    let examples = cmd
        .get_after_long_help()
        .is_some_and(|t| t.to_string().starts_with("Examples:"));
    let mut buf = Vec::new();
    Man::new(cmd).render(&mut buf)?;
    let page = String::from_utf8(buf).expect("clap_mangen writes UTF-8");
    const EXTRA: &str = "\n.SH EXTRA\n";
    let Some(at) = page.find(EXTRA) else {
        return Ok(page.into_bytes());
    };
    let body_start = at + EXTRA.len();
    let end = page[body_start..]
        .find("\n.SH ")
        .map_or(page.len(), |e| body_start + e + 1);
    let body = &page[body_start..end];
    let section = if examples {
        let lines: Vec<&str> = body.lines().filter(|l| l.trim() != "Examples:").collect();
        format!(".SH EXAMPLES\n.nf\n{}\n.fi\n", lines.join("\n"))
    } else if top {
        let mut table = String::new();
        for row in tapectl::error::EXIT_CODE_TABLE {
            table.push_str(&format!(
                ".TP\n\\fB{}\\fR\n{} ({})\n",
                row.code,
                roff_text(row.meaning),
                roff_text(row.commands)
            ));
        }
        format!(".SH \"EXIT STATUS\"\n{body}{table}")
    } else {
        format!(".SH EXTRA\n{body}")
    };
    Ok(format!("{}{section}{}", &page[..at + 1], &page[end..]).into_bytes())
}

/// `text` for a roff text line: backslashes and hyphens escaped, and a
/// leading `.` or `'` kept from reading as a request.
fn roff_text(text: &str) -> String {
    let escaped = text.replace('\\', "\\e").replace('-', "\\-");
    match escaped.chars().next() {
        Some('.' | '\'') => format!("\\&{escaped}"),
        _ => escaped,
    }
}
