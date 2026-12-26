//! The spellings 2.5.0 removed are ordinary clap errors (ADR-0012 items
//! 258(d) and 365 Q23: no refusal by name), and what the operator types in
//! each one's place parses. The table is `docs/releases/2.5.0.md`'s.

use clap::error::ErrorKind;

fn parse(line: &str) -> Result<tapectl::cli::Cli, clap::Error> {
    let argv: Vec<std::ffi::OsString> = std::iter::once("tapectl")
        .chain(line.split_whitespace())
        .map(Into::into)
        .collect();
    tapectl::cli::try_parse_from(&argv)
}

/// `line` is refused as `kind`, and each of `instead` parses.
fn gone(line: &str, kind: ErrorKind, instead: &[&str]) {
    match parse(line) {
        Ok(_) => panic!("`tapectl {line}` still parses"),
        Err(e) => {
            assert_eq!(e.kind(), kind, "`tapectl {line}`: {e}");
            assert_eq!(e.exit_code(), 2);
        }
    }
    for line in instead {
        if let Err(e) = parse(line) {
            panic!("`tapectl {line}`, its replacement: {e}");
        }
    }
}

#[test]
fn volume_compact_write_is_volume_write() {
    gone(
        "volume compact-write --to L2",
        ErrorKind::InvalidSubcommand,
        &["volume write L2 --full-confirm"],
    );
}

#[test]
fn volume_compact_is_its_three_steps() {
    gone(
        "volume compact L1 --to L2",
        ErrorKind::InvalidSubcommand,
        &[
            "volume compact-read L1",
            "volume write L2 --full-confirm",
            "volume compact-finish L1",
        ],
    );
}

#[test]
fn volume_rewrite_is_the_by_hand_steps() {
    gone(
        "volume rewrite L1 --label L2",
        ErrorKind::InvalidSubcommand,
        &[
            "volume compact-read L1",
            "volume retire L1",
            "cartridge erase --confirm-label L1",
            "volume write L2 --init --full-confirm",
            "volume compact-finish L1",
        ],
    );
}

#[test]
fn report_fire_risk_is_audit() {
    gone(
        "report fire-risk",
        ErrorKind::InvalidSubcommand,
        &["audit", "status"],
    );
}

#[test]
fn report_tape_only_is_the_unit_list_and_report_needs() {
    gone(
        "report tape-only",
        ErrorKind::InvalidSubcommand,
        &["unit list --status tape_only", "report needs --all"],
    );
}

#[test]
fn unit_init_bulk_is_a_collection_or_unit_init() {
    gone(
        "unit init-bulk /data --tenant t",
        ErrorKind::InvalidSubcommand,
        &[
            "collection add photos /data --tenant t",
            "unit init /data/a --tenant t",
        ],
    );
}

#[test]
fn restore_unit_and_volume_take_no_scratch() {
    gone(
        "restore unit u --from L1 --to /d --scratch /s",
        ErrorKind::UnknownArgument,
        &[
            "restore unit u --from L1 --to /d",
            "restore file u f --from L1 --to /d --scratch /s",
        ],
    );
    gone(
        "restore volume L1 --to /d --scratch /s",
        ErrorKind::UnknownArgument,
        &["restore volume L1 --to /d"],
    );
}
