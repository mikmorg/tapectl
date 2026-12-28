//! Operator-facing help text (issue #357).
//!
//! Every `about`, `long_about` and argument help string in the clap tree is
//! read by an operator (and by an heir following `docs/cli/`), so it must
//! not carry GitHub issue numbers — the *why* an operator needs is said in
//! words or with an ADR reference — and it must not teach a `--device
//! /dev/nstN` example: tape device numbering is not stable across reboots,
//! so examples use the `/dev/tape/by-id/…-nst` path. This walks the whole
//! tree rather than a list of commands, so a new subcommand is covered the
//! day it is added.

use clap::CommandFactory;
use tapectl::cli::{Cli, EVERYDAY, HELP_GROUPS, RARE, RARE_HEADING};

/// `(command path, text)` for every help string under `cmd`.
fn help_texts(cmd: &clap::Command, path: &str, out: &mut Vec<(String, String)>) {
    let own = [
        cmd.get_about(),
        cmd.get_long_about(),
        cmd.get_before_help(),
        cmd.get_before_long_help(),
        cmd.get_after_help(),
        cmd.get_after_long_help(),
    ];
    for text in own.into_iter().flatten() {
        out.push((path.to_string(), text.to_string()));
    }
    for arg in cmd.get_arguments() {
        for text in [arg.get_help(), arg.get_long_help()].into_iter().flatten() {
            out.push((format!("{path} --{}", arg.get_id()), text.to_string()));
        }
    }
    for sub in cmd.get_subcommands() {
        help_texts(sub, &format!("{path} {}", sub.get_name()), out);
    }
}

fn all_help_texts() -> Vec<(String, String)> {
    let mut out = Vec::new();
    help_texts(&Cli::command(), "tapectl", &mut out);
    out
}

/// `#` immediately followed by a digit: an issue reference like `#139`.
fn issue_reference(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(1))
        .find(|&i| bytes[i] == b'#' && bytes[i + 1].is_ascii_digit())
        .map(|i| {
            let end = (i + 1..bytes.len())
                .find(|&j| !bytes[j].is_ascii_digit())
                .unwrap_or(bytes.len());
            &text[i..end]
        })
}

#[test]
fn help_text_carries_no_issue_numbers() {
    let texts = all_help_texts();
    // Positive control: the walk must actually reach help text, or "found
    // nothing" would pass by searching nothing.
    assert!(
        texts.len() > 200,
        "the clap walk found only {} help strings",
        texts.len()
    );
    assert!(issue_reference("see #139 here") == Some("#139"));
    assert!(issue_reference("slice 1 of 3, ADR-0012").is_none());

    let offenders: Vec<String> = texts
        .iter()
        .filter_map(|(path, text)| issue_reference(text).map(|n| format!("{path}: {n}")))
        .collect();
    assert!(
        offenders.is_empty(),
        "help text an operator reads carries issue numbers (say the why in words, or \
         cite the ADR):\n{}",
        offenders.join("\n")
    );
}

#[test]
fn help_examples_never_name_a_numbered_tape_device() {
    let offenders: Vec<String> = all_help_texts()
        .into_iter()
        .filter(|(_, text)| {
            text.contains("--device /dev/nst") || text.contains("--device-tape /dev/nst")
        })
        .map(|(path, text)| format!("{path}: {text}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "help examples must use /dev/tape/by-id/…-nst — /dev/nstN numbering is not \
         stable across reboots:\n{}",
        offenders.join("\n")
    );
}

/// Issue #361: one meaning per word. "Receipt" is the recipient list a
/// stage set was encrypted to (CONTEXT.md), and a warehouse provider's own
/// receipt for a deposit; the per-stage-set text files are stage reports,
/// in `<home>/stage-reports/`. The two help strings that list the home's
/// contents said "receipts" until then.
#[test]
fn receipt_in_help_means_only_the_recipients_or_a_deposit() {
    // `(path, why the word is right there)`.
    const ALLOWED: &[(&str, &str)] = &[
        (
            "tapectl init --escrow_public_key",
            "the escrow receipt: every tape's recipient list names this key",
        ),
        (
            "tapectl volume deposit add --receipt",
            "the warehouse provider's own receipt for a deposit",
        ),
    ];
    let texts = all_help_texts();
    let mentions = |text: &str| text.to_lowercase().contains("receipt");

    // Positive control: each allowance is still used, so the search reads
    // the texts it claims to and the list does not outlive its reasons.
    for (path, why) in ALLOWED {
        assert!(
            texts.iter().any(|(p, t)| p == path && mentions(t)),
            "{path} no longer says \"receipt\" ({why}) — drop it from ALLOWED"
        );
    }
    let offenders: Vec<String> = texts
        .iter()
        .filter(|(p, t)| mentions(t) && !ALLOWED.iter().any(|(a, _)| a == p))
        .map(|(p, t)| format!("{p}: {t}"))
        .collect();
    assert!(
        offenders.is_empty(),
        "\"receipt\" means the recipient list (CONTEXT.md) or a deposit's receipt; the \
         per-stage-set files are stage reports:\n{}",
        offenders.join("\n")
    );

    // The two home listings name the directory by its current name.
    for flag in ["tapectl --home", "tapectl --config"] {
        let said: Vec<String> = texts
            .iter()
            .filter(|(p, _)| p == flag)
            .map(|(_, t)| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert!(
            said.iter()
                .any(|t| t.contains("stage-reports") || t.contains("stage reports")),
            "{flag}'s help lists the home's contents, stage reports among them: {said:?}"
        );
    }
}

/// Top-level commands exempt from the rules below. Empty since Wave 6's
/// integration (1.9.0): every command is held to them.
const PENDING_WAVE6: &[&str] = &[];

/// The longest first paragraph `-h` may show: one line of help text. Item
/// 211 asks that each command's and option's first paragraph be one line;
/// how clap then wraps it depends on the terminal's width and the widest
/// option name beside it, so the text is judged, not one rendering of it
/// (coordinator's ruling at Wave 6: 6B kept to 92 characters).
const SHORT_HELP_MAX: usize = 92;

/// Every visible command under the grouped, built tree the binary parses,
/// with its path, skipping the top-level commands in [`PENDING_WAVE6`],
/// every hidden stub, and the inside of clap's `help` commands (copies of the
/// commands they name, checked where they are).
fn visible_commands() -> Vec<(String, clap::Command)> {
    fn walk(cmd: &clap::Command, path: &str, depth: usize, out: &mut Vec<(String, clap::Command)>) {
        out.push((path.to_string(), cmd.clone()));
        if cmd.get_name() == "help" && depth > 0 {
            return;
        }
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() || (depth == 0 && PENDING_WAVE6.contains(&sub.get_name())) {
                continue;
            }
            walk(sub, &format!("{path} {}", sub.get_name()), depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(&tapectl::cli::command(), "tapectl", 0, &mut out);
    out
}

/// `(path, every help text)` for every visible command and option: the
/// commands of [`visible_commands`], and each one's own options (a global
/// option once, at the top).
fn visible_help_texts() -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for (path, cmd) in visible_commands() {
        let own = [
            cmd.get_about(),
            cmd.get_long_about(),
            cmd.get_before_help(),
            cmd.get_before_long_help(),
            cmd.get_after_help(),
            cmd.get_after_long_help(),
        ];
        out.push((
            path.clone(),
            own.into_iter().flatten().map(|t| t.to_string()).collect(),
        ));
        let top = path == "tapectl";
        for arg in cmd
            .get_arguments()
            .filter(|a| !a.is_hide_set() && (top || !a.is_global_set()))
        {
            out.push((
                format!("{path} --{}", arg.get_id()),
                [arg.get_help(), arg.get_long_help()]
                    .into_iter()
                    .flatten()
                    .map(|t| t.to_string())
                    .collect(),
            ));
        }
    }
    out
}

/// The entries `-h` shows for `cmd` whose first paragraph is not one line of
/// at most [`SHORT_HELP_MAX`] characters: the command's own description, each
/// visible argument and option, and each visible subcommand's description.
fn long_short_help(cmd: &clap::Command) -> Vec<String> {
    let mut found = Vec::new();
    let mut check = |what: String, text: Option<&clap::builder::StyledStr>| {
        if let Some(t) = text {
            let t = t.to_string();
            if t.contains('\n') || t.chars().count() > SHORT_HELP_MAX {
                found.push(format!("{what}: {t}"));
            }
        }
    };
    check("about".to_string(), cmd.get_about());
    for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
        let name = arg
            .get_long()
            .map(|l| format!("--{l}"))
            .unwrap_or_else(|| format!("<{}>", arg.get_id()));
        check(name, arg.get_help());
    }
    for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
        check(sub.get_name().to_string(), sub.get_about());
    }
    found
}

/// ADR-0012 item 211: `-h` gives one line per command and per option (the
/// first paragraph of its doc comment) and `--help` the rest. Judged on the
/// first paragraph itself ([`SHORT_HELP_MAX`]). A tree walk, so a command
/// added later is held to it the day it is added.
#[test]
fn every_short_help_is_one_line() {
    let commands = visible_commands();
    // Positive controls: the walk reaches the tree, and the check tells a
    // wrapped entry from a short one.
    assert!(
        commands.len() > 40,
        "the walk found only {} commands",
        commands.len()
    );
    let control = clap::Command::new("control")
        .about("Short")
        .arg(clap::Arg::new("fine").long("fine").help("One short line"))
        .arg(
            clap::Arg::new("long")
                .long("long")
                .help("word ".repeat(SHORT_HELP_MAX / 4)),
        );
    let found = long_short_help(&control);
    assert!(
        !found.is_empty() && found.iter().all(|w| w.contains("--long")),
        "the check finds the one long entry: {found:?}"
    );

    let offenders: Vec<String> = commands
        .iter()
        .flat_map(|(path, cmd)| {
            long_short_help(cmd)
                .into_iter()
                .map(move |w| format!("{path} -h: {w}"))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "-h shows one line per command and option: shorten the first paragraph of its doc \
         comment and put the rest in a second paragraph, which --help shows:\n{}",
        offenders.join("\n")
    );
}

/// The code path `text` names, if it names one: a source file, a Rust path,
/// a design document or a section sign (ADR-0012 item 211: help names no
/// code paths; an operator reads it, and the why is said in words or with
/// an ADR).
fn code_path(text: &str) -> Option<String> {
    for needle in ["src/", "docs/design", "§"] {
        if text.contains(needle) {
            return Some(needle.to_string());
        }
    }
    let words = text.split(|c: char| c.is_whitespace() || "`()[],;\"'".contains(c));
    for word in words {
        let word = word.trim_end_matches(['.', ':']);
        if word.ends_with(".rs") && word.len() > 3 {
            return Some(word.to_string());
        }
        if let Some(i) = word.find("::") {
            let (before, after) = (&word[..i], &word[i + 2..]);
            let ident = |s: &str| {
                s.chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            };
            if ident(before) && ident(after) {
                return Some(word.to_string());
            }
        }
    }
    None
}

#[test]
fn help_names_no_code_paths() {
    // Positive controls: each shape the ruling names is caught, and plain
    // prose (an ADR, a TOML key, a URL) is not.
    for bad in [
        "see cli::consent",
        "src/staging/clean.rs",
        "`staging/clean.rs`",
        "docs/design/layout-session.md",
        "as §7 says",
        "Generation::parse accepts it",
    ] {
        assert!(code_path(bad).is_some(), "{bad}");
    }
    for good in [
        "ADR-0012 item 211",
        "backends.lto[0].enospc_buffer",
        "https://hc-ping.com/x",
        "time: 10:30",
        "docs/troubleshooting.md",
    ] {
        assert_eq!(code_path(good), None, "{good}");
    }
    let items = visible_help_texts();
    assert!(
        items.len() > 150,
        "the walk found only {} items",
        items.len()
    );
    let offenders: Vec<String> = items
        .iter()
        .flat_map(|(path, texts)| {
            texts
                .iter()
                .filter_map(move |t| code_path(t).map(|p| format!("{path}: {p}")))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "help an operator reads names code paths; say it in words or cite the ADR:\n{}",
        offenders.join("\n")
    );
}

/// ADR-0012 item 211: `tapectl --help` groups the commands by job, in
/// workflow order. Every visible top-level command is in exactly one group,
/// no hidden stub of a removed spelling is in any, and the help the binary
/// prints lists them so. `tapectl -h` lists none of them: it is the everyday
/// screen.
#[test]
fn the_top_level_help_lists_every_visible_command_once_in_its_group() {
    // The lists are laid out for 80 columns: clap has nothing to wrap there.
    let mut cmd = tapectl::cli::command().term_width(80);
    let visible: std::collections::BTreeSet<String> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .map(|s| s.get_name().to_string())
        .collect();
    let hidden: Vec<String> = cmd
        .get_subcommands()
        .filter(|s| s.is_hide_set())
        .map(|s| s.get_name().to_string())
        .collect();
    // Positive control: `help` is among the visible. No stub of a removed
    // spelling is left to be hidden (ADR-0012 item 258(d)): the one hidden
    // command is `setup --system`'s own half (2.6.0, plan 5.1).
    assert!(visible.contains("help") && visible.contains("status"));
    assert_eq!(hidden, ["setup-service"]);

    let grouped: Vec<String> = HELP_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter().map(|n| n.to_string()))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for name in &grouped {
        assert!(seen.insert(name.clone()), "{name} is in two groups");
        assert!(
            visible.contains(name),
            "{name} is grouped and not a visible command"
        );
    }
    assert_eq!(seen, visible, "every visible command is in a group");

    let help = cmd.render_long_help().to_string();
    let everyday: Vec<(String, Vec<String>)> = titled(EVERYDAY);
    let want: Vec<(String, Vec<String>)> = everyday
        .iter()
        .cloned()
        .chain(titled(HELP_GROUPS))
        .collect();
    assert_eq!(blocks(&help), want, "{help}");

    let short = cmd.render_help().to_string();
    assert_eq!(blocks(&short), everyday, "{short}");
    assert!(
        short.contains("Every command, by job:  tapectl --help"),
        "{short}"
    );
}

fn titled(table: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    table
        .iter()
        .map(|(h, names)| {
            let names = names.iter().map(|n| n.to_string()).collect();
            (h.to_string(), names)
        })
        .collect()
}

/// Each block of commands `help` prints, in order: its heading and the names
/// under it. A name ends at the two spaces before its about.
fn blocks(help: &str) -> Vec<(String, Vec<String>)> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for line in help
        .lines()
        .skip_while(|l| !l.starts_with("Usage:"))
        .skip(1)
    {
        if let Some(heading) = line.strip_suffix(':').filter(|h| !h.starts_with(' ')) {
            found.push((heading.to_string(), Vec::new()));
        } else if let (Some((_, names)), Some(entry)) = (found.last_mut(), line.strip_prefix("  "))
        {
            // A long about's second line stands under its first word.
            if !entry.starts_with(' ') {
                names.push(entry.split("  ").next().unwrap().to_string());
            }
        }
    }
    found.retain(|(h, _)| h != "Options" && h != tapectl::cli::GLOBAL_OPTIONS);
    found
}

/// The command at `path` (words separated by one space), if there is one.
fn at<'c>(cmd: &'c clap::Command, path: &str) -> Option<&'c clap::Command> {
    path.split(' ')
        .try_fold(cmd, |at, word| at.find_subcommand(word))
}

/// Every path of the everyday screen and of the rare block is a command.
#[test]
fn every_everyday_and_rare_path_is_a_command() {
    let cmd = tapectl::cli::command();
    assert!(at(&cmd, "volume no-such").is_none(), "positive control");
    let mut seen = std::collections::BTreeSet::new();
    for path in EVERYDAY
        .iter()
        .flat_map(|(_, paths)| paths.iter())
        .chain(RARE)
    {
        let found = at(&cmd, path).unwrap_or_else(|| panic!("no command `{path}`"));
        assert!(!found.is_hide_set(), "{path}");
        assert!(seen.insert(path), "{path} is named twice");
    }
}

/// A group with a rare command lists each of its commands once, the rare ones
/// under their own heading, in both of its helps, with the one-line about;
/// any other group's help is clap's own.
#[test]
fn a_split_group_lists_each_of_its_commands_in_one_block() {
    let mut split = 0;
    for (path, mut cmd) in visible_commands() {
        if path == "tapectl" || cmd.get_subcommands().next().is_none() {
            continue;
        }
        let group = path.strip_prefix("tapectl ").unwrap().to_string();
        let mut want = [("Commands", Vec::new()), (RARE_HEADING, Vec::new())];
        for sub in cmd.get_subcommands() {
            let rare = RARE.contains(&format!("{group} {}", sub.get_name()).as_str());
            want[usize::from(rare)].1.push(sub.get_name().to_string());
        }
        let is_split = !want[1].1.is_empty();
        split += usize::from(is_split);
        let want: Vec<(String, Vec<String>)> = want
            .into_iter()
            .take(1 + usize::from(is_split))
            .map(|(h, names)| (h.to_string(), names))
            .collect();
        for help in [
            cmd.render_help().to_string(),
            cmd.render_long_help().to_string(),
        ] {
            if is_split {
                assert_eq!(blocks(&help), want, "{path}:\n{help}");
            } else {
                assert!(!help.contains(RARE_HEADING), "{path}:\n{help}");
            }
        }
    }
    assert!(split >= 9, "positive control: {split} groups are split");
}

/// UX-16 (ADR-0012 item 339): the global options are listed once, in the
/// top-level help. A subcommand's help, short and long, has no global
/// options heading and lists none of them, and the subcommand still parses
/// each one where it stands.
#[test]
fn the_global_options_are_listed_in_the_top_level_help_only() {
    let globals = [
        "--json",
        "--dry-run",
        "--verbose",
        "--quiet",
        "--yes",
        "--config",
        "--home",
    ];
    let mut top = tapectl::cli::command();
    for help in [
        top.render_help().to_string(),
        top.render_long_help().to_string(),
    ] {
        assert!(help.contains(tapectl::cli::GLOBAL_OPTIONS), "{help}");
        for g in globals {
            assert!(help.contains(g), "the top-level help lists {g}:\n{help}");
        }
    }
    let mut leaves = 0;
    for (path, mut cmd) in visible_commands()
        .into_iter()
        .filter(|(p, _)| p != "tapectl")
    {
        for help in [
            cmd.render_help().to_string(),
            cmd.render_long_help().to_string(),
        ] {
            assert!(
                !help.contains(tapectl::cli::GLOBAL_OPTIONS),
                "{path} lists the global options:\n{help}"
            );
            // An option line, not a mention in a command's own text.
            for line in help.lines().map(str::trim_start) {
                let option = line.split_once(", ").map_or(line, |(_, long)| long);
                for g in ["--json", "--verbose", "--quiet", "--home"] {
                    assert!(
                        !(line.starts_with('-') && option.starts_with(g)),
                        "{path} lists {g}:\n{help}"
                    );
                }
            }
        }
        leaves += 1;
    }
    assert!(
        leaves > 100,
        "positive control: {leaves} subcommands walked"
    );
    let argv: Vec<std::ffi::OsString> = [
        "tapectl", "volume", "verify", "L1", "--json", "-n", "-v", "-q", "-y", "--home", "/h",
    ]
    .iter()
    .map(Into::into)
    .collect();
    let cli = tapectl::cli::try_parse_from(&argv).expect("a global option parses below the top");
    assert!(cli.json && cli.dry_run && cli.verbose && cli.quiet && cli.yes);
    assert_eq!(cli.home.as_deref(), Some("/h"));
}

#[path = "../examples/cli_md/render.rs"]
#[allow(dead_code)]
mod cli_md;

/// ADR-0012 item 212: the CLI reference has one exit-code table, and it is
/// `tapectl::error::EXIT_CODE_TABLE` rendered: every row of the constant is a
/// row of the reference's table, in order, and the README the generator
/// writes carries that table whole.
#[test]
fn the_reference_s_exit_code_table_is_the_constant() {
    let table = cli_md::render_exit_codes();
    let rows: Vec<&str> = table
        .lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| Exit"))
        .collect();
    assert_eq!(rows.len(), tapectl::error::EXIT_CODE_TABLE.len(), "{table}");
    for (line, row) in rows.iter().zip(tapectl::error::EXIT_CODE_TABLE) {
        assert!(line.starts_with(&format!("| {} | ", row.code)), "{line}");
        assert!(line.contains(&row.meaning.replace('|', "\\|")), "{line}");
    }
    use clap::CommandFactory;
    let mut cmd = tapectl::cli::Cli::command().version(tapectl::build_info::PKG_VERSION);
    cmd.build();
    let pages = cli_md::render_all(&cmd);
    let readme = &pages.iter().find(|(n, _)| n == "README.md").unwrap().1;
    assert!(readme.contains(&table), "the README renders the constant");
}

/// Issue #281's own specific claim, kept as a named assertion because a
/// drift check (`tests/man_fresh.rs`) would go quiet the moment someone
/// regenerated the man page from a help text that had been changed BACK.
/// Moved here from `tests/man_matches_help.rs`, whose prose comparison
/// `man_fresh` subsumes (review 15 PR3-8).
///
/// `InterruptedSession::resume_checking`'s `AlreadySealed` arm routes
/// through `resume_reconfirm_eligible` and returns `ResumeOutcome::
/// Confirming` — no seal call, no quarantine — when the tape proves it is
/// this session's own. The help must not tell the operator otherwise, since
/// the message `volume write` prints at that exact moment sends them here.
#[test]
fn volume_resume_help_does_not_promise_to_quarantine_an_already_sealed_tape() {
    let root = Cli::command();
    let volume = root
        .get_subcommands()
        .find(|c| c.get_name() == "volume")
        .expect("volume subcommand");
    let resume = volume
        .get_subcommands()
        .find(|c| c.get_name() == "resume")
        .expect("volume resume subcommand");
    let help = resume
        .get_long_about()
        .or_else(|| resume.get_about())
        .expect("volume resume must have help text")
        .to_string();

    // The falsified sentence, in the shape it actually shipped.
    let quarantines_sealed = help.contains("quarantining the volume)")
        && help.contains("tape is already\n    /// sealed")
        || help.contains("or if the tape is already sealed");
    assert!(
        !quarantines_sealed,
        "resume's help must not claim an already-sealed tape is refused and \
         quarantined — commit 8b061b7 made that false, and `volume write` \
         prints \"run `tapectl volume resume <label>`\" in exactly that \
         situation. Help was:\n{help}"
    );

    // The positive control: without it, the assertion above would also pass
    // for help text that said nothing about sealed tapes at all, which is
    // the silence that caused #281 rather than a fix for it.
    assert!(
        help.contains("RE-CONFIRMED") || help.to_lowercase().contains("re-confirm"),
        "resume's help must say what DOES happen to an already-sealed tape, \
         not merely omit the wrong claim. Help was:\n{help}"
    );
}

/// Review 16 CSD-3: `--json` wraps every command's output in one JSON
/// document except two, which print their payload as it is: `key export`
/// (the recipient line) and `completions` (the script). The flag's help says
/// so, and so does each of the two, so a caller that parses every stdout as
/// JSON learns of the exception where it reads about the flag.
#[test]
fn the_json_help_names_the_two_commands_that_print_their_payload_as_it_is() {
    let texts = all_help_texts();
    let of = |path: &str| -> String {
        let found: Vec<&str> = texts
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, t)| t.as_str())
            .collect();
        assert!(!found.is_empty(), "no help text at {path:?}");
        found.join("\n")
    };
    let json = of("tapectl --json");
    assert!(
        json.contains("`key export`") && json.contains("`completions`"),
        "--json names its two exceptions: {json}"
    );
    for path in ["tapectl key export", "tapectl completions"] {
        let own = of(path);
        assert!(
            own.contains("--json"),
            "{path} says what --json does to it: {own}"
        );
    }
    // Positive control: a command that does print a document says no such thing.
    assert!(!of("tapectl key list").contains("as it is"));
}
