use clap::Parser;

/// Every `tapectl ...` command a message names, in order: each backtick
/// span that starts with `tapectl `, and each line that is nothing but
/// one (the indented recipe lines of a refusal). Each `<PLACEHOLDER>`
/// (which may contain spaces) is filled by `fill` (matched by its text
/// including the angle brackets) or, failing that, by the word
/// `placeholder`.
pub(crate) fn named_commands(msg: &str, fill: &[(&str, &str)]) -> Vec<String> {
    let spans = msg.split('`').skip(1).step_by(2);
    let lines = msg
        .lines()
        .map(str::trim)
        .filter(|line| !line.contains('`'));
    spans
        .chain(lines)
        .filter(|span| span.starts_with("tapectl "))
        .map(|span| {
            let mut out = String::new();
            let mut rest = span;
            while let Some(open) = rest.find('<') {
                out.push_str(&rest[..open]);
                let Some(len) = rest[open..].find('>') else {
                    out.push_str(&rest[open..]);
                    rest = "";
                    break;
                };
                let name = &rest[open..=open + len];
                out.push_str(
                    fill.iter()
                        .find(|(from, _)| *from == name)
                        .map_or("placeholder", |(_, to)| *to),
                );
                rest = &rest[open + len + 1..];
            }
            out.push_str(rest);
            out.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .collect()
}

/// Panics unless `command` (a whole `tapectl ...` line) is a command line
/// the CLI parses.
pub(crate) fn assert_parses(command: &str) {
    let argv: Vec<&str> = command.split_whitespace().collect();
    crate::cli::Cli::try_parse_from(&argv)
        .unwrap_or_else(|e| panic!("{command:?} is not a command line the CLI accepts: {e}"));
}

/// `msg` puts each of `expected` in backticks (placeholders already
/// filled as `fill` fills them) and the CLI parses each. A message may
/// also mention a command to explain it (`tapectl volume write` as the
/// thing consuming a file), which is not a remedy and is not parsed.
pub(crate) fn assert_names_parsing_commands(msg: &str, fill: &[(&str, &str)], expected: &[&str]) {
    let named = named_commands(msg, fill);
    for want in expected {
        assert!(
            named.iter().any(|n| n == want),
            "{want:?} is not among the commands named: {named:?}\nin: {msg}"
        );
        assert_parses(want);
    }
}

/// Runs a printed `tapectl stage ...` line as the binary would: clap parses
/// it, and `stage::run` gets the parsed command and the line's global flags.
/// For a test that follows a remedy to its end rather than reading its words
/// (review 16 M1): a release a message names must release, in the state the
/// message is printed in.
pub(crate) fn run_stage_command(
    command: &str,
    conn: &rusqlite::Connection,
    paths: &crate::config::TapectlPaths,
    config: &crate::config::Config,
) -> crate::error::Result<()> {
    let argv: Vec<&str> = command.split_whitespace().collect();
    let cli = crate::cli::Cli::try_parse_from(&argv)
        .unwrap_or_else(|e| panic!("{command:?} is not a command line the CLI accepts: {e}"));
    let globals = cli.globals();
    match &cli.command {
        crate::cli::Commands::Stage { command } => {
            crate::cli::stage::run(conn, paths, config, command, globals)
        }
        _ => panic!("{command:?} is not a `tapectl stage` command"),
    }
}
