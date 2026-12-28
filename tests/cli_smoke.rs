//! CLI smoke layer (issue #44).
//!
//! Two jobs:
//!   1. `clap`'s own `debug_assert()` catches malformed derive definitions
//!      (conflicting arg ids, bad defaults, etc.) that only surface at
//!      startup, before any test ever exercises the command.
//!   2. A handful of `try_parse_from` cases pin the flag surface for
//!      commands reachable from this crate, and a process-level smoke run
//!      exercises the real binary end-to-end against a throwaway `HOME` —
//!      never the operator's real `~/.tapectl`.
//!
//! `#[cfg(test)]` items in the lib crate (e.g. `db::open_memory`) are not
//! visible from here — this is a separate integration-test binary, so
//! process-level tests are the only way to reach `main`'s dispatch.

#[path = "common/stub.rs"]
mod stub;

use clap::{CommandFactory, Parser};
use rusqlite::params;
use std::process::Command;
use tapectl::cli::Cli;
use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
// `cli::run` detaches stdin, so `cli::consent::confirm`'s non-interactive
// branch is exercised whatever stdin the suite runs with (issue #237's
// `volume abort` tests spell it `run_tapectl_noninteractive`).
use cli::{run as run_tapectl, run as run_tapectl_noninteractive};

/// clap's own consistency check: catches conflicting ids, invalid
/// defaults, duplicate short flags, etc. across the whole derive tree.
#[test]
fn cli_debug_assert() {
    Cli::command().debug_assert();
}

/// Issue #391 follow-up: `capacity_refusal_note` tells the operator to
/// raise the ceiling "for this write with --fill-ceiling", so every write
/// planned afresh takes that flag, as `volume write` does. `volume resume`
/// re-uses its frozen plan, whose budget was fixed when it was planned, and
/// takes no such flag.
#[test]
fn every_write_planned_afresh_takes_fill_ceiling() {
    for args in [
        vec!["tapectl", "volume", "write", "L", "--fill-ceiling", "99%"],
        vec![
            "tapectl",
            "collection",
            "run",
            "--label",
            "L",
            "--fill-ceiling",
            "99%",
        ],
    ] {
        Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    }
    assert!(
        Cli::try_parse_from(["tapectl", "volume", "resume", "L", "--fill-ceiling", "99%"]).is_err(),
        "a resume's plan is frozen"
    );
}

/// ADR-0012 item 365 (Q23): `quick-archive` is removed, and its spelling
/// is an ordinary clap error (item 258(d)): no named refusal. The positive
/// control: the same parser takes `volume write`.
#[test]
fn quick_archive_is_not_a_command() {
    let Err(err) = Cli::try_parse_from([
        "tapectl",
        "quick-archive",
        "/src",
        "--tenant",
        "t",
        "--volume",
        "L",
    ]) else {
        panic!("quick-archive must not parse");
    };
    assert_eq!(
        err.kind(),
        clap::error::ErrorKind::InvalidSubcommand,
        "{err}"
    );
    Cli::try_parse_from(["tapectl", "volume", "write", "L"])
        .expect("positive control: volume write parses");
}

#[test]
fn parses_bare_init() {
    let cli = Cli::try_parse_from(["tapectl", "init"]).expect("init should parse");
    assert!(matches!(cli.command, tapectl::cli::Commands::Init { .. }));
    assert!(!cli.json);
}

#[test]
fn parses_init_with_operator() {
    let cli = Cli::try_parse_from(["tapectl", "init", "--operator", "alice"])
        .expect("init --operator should parse");
    match cli.command {
        tapectl::cli::Commands::Init { operator, .. } => {
            assert_eq!(operator.as_deref(), Some("alice"));
        }
        _ => panic!("expected Init"),
    }
}

/// Issue #140: `init` used to write `staging.directory = "/mnt/staging"` —
/// a path that does not exist on a stock machine and is root-owned where it
/// does, so `config check` warned about the default on every fresh install.
/// It now writes `<home>/staging` and CREATES it, 0700 like the rest of the
/// home, under whatever `--home` was actually used.
#[test]
fn init_creates_a_staging_directory_under_the_home_it_was_given() {
    use std::os::unix::fs::PermissionsExt;

    let home = TempDir::new().unwrap();
    let out = run_tapectl(home.path(), &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `run_tapectl` sets HOME, so the tapectl home is `$HOME/.tapectl`.
    let staging = home.path().join(".tapectl").join("staging");
    assert!(
        staging.is_dir(),
        "init did not create {}",
        staging.display()
    );
    let mode = std::fs::metadata(&staging).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "staging dir mode is {mode:o}, expected 700");

    let config = std::fs::read_to_string(home.path().join(".tapectl").join("config.toml")).unwrap();
    assert!(
        config.contains(staging.to_str().unwrap()),
        "config.toml does not point at the staging dir init created:\n{config}"
    );
    assert!(
        !config.contains("/mnt/staging"),
        "the old unusable default is still being written:\n{config}"
    );

    // And `config check` is now quiet about staging on a fresh install,
    // which is the whole point — a default that is always wrong turns its
    // own warning into noise.
    let check = run_tapectl(home.path(), &["config", "check"]);
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(
        !text.contains("staging directory") || !text.contains("does not exist"),
        "config check still warns about staging on a fresh init:\n{text}"
    );
}

#[test]
fn init_creates_the_escrow_recipient_and_prints_its_secret_to_stderr() {
    // Q3 (CTO 2026-09-10): `init` creates the permanent escrow recipient so the
    // stage-before-escrow window (issue #115) never opens. The once-only secret
    // is a human ceremony warning — stderr, never stdout — so `init --json`
    // stays parseable.
    let home = TempDir::new().unwrap();
    let out = run_tapectl(home.path(), &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains("AGE-SECRET-KEY"),
        "the escrow secret must NOT be on stdout:\n{stdout}"
    );
    assert!(
        stderr.contains("AGE-SECRET-KEY"),
        "the escrow secret must be printed to stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("escrow:"),
        "init stdout should name the escrow public key:\n{stdout}"
    );

    // A second `key generate --escrow` must refuse — init already made one.
    let again = run_tapectl(home.path(), &["key", "generate", "--escrow"]);
    assert!(
        !again.status.success(),
        "escrow should already be registered by init; a second generate must refuse"
    );

    // `--no-escrow` opts out entirely (no secret, no registration).
    let home2 = TempDir::new().unwrap();
    let out2 = run_tapectl(home2.path(), &["init", "--no-escrow"]);
    assert!(out2.status.success());
    assert!(
        !String::from_utf8_lossy(&out2.stderr).contains("AGE-SECRET-KEY"),
        "--no-escrow must not generate an escrow secret"
    );
}

/// #139: a rebuilt machine registers the ORIGINAL escrow identity at init
/// instead of minting a replacement — the disaster-recovery arm. No secret
/// exists on this machine to print; the secret half lives only on the heir
/// kit that carries the public key being adopted here.
#[test]
fn init_with_escrow_public_key_adopts_it_and_prints_no_secret() {
    let kp = tapectl::crypto::keys::generate_keypair();
    let home = TempDir::new().unwrap();
    let out = run_tapectl(
        home.path(),
        &["init", "--escrow-public-key", &kp.public_key, "--json"],
    );
    assert!(
        out.status.success(),
        "init --escrow-public-key failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("AGE-SECRET-KEY-"),
        "adopting an existing escrow key must not print a secret:\n{stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("init --json stdout did not parse as whole JSON: {e}\n{stdout}")
    });
    assert_eq!(
        parsed["escrow_public_key"].as_str(),
        Some(kp.public_key.as_str()),
        "escrow_public_key should carry the adopted key, not a freshly minted one"
    );

    let db_path = home.path().join(".tapectl").join("tapectl.db");
    let conn = tapectl::db::open(&db_path).expect("open the initialized db");
    let registered = tapectl::db::queries::escrow_public_key(&conn)
        .expect("query escrow_public_key")
        .expect("an escrow key should be registered");
    assert_eq!(registered, kp.public_key);
}

/// Same as above, but the key is supplied as a path to a `.pub` file — the
/// form `read_or_parse_public_key` also accepts.
#[test]
fn init_with_escrow_public_key_accepts_a_pub_file() {
    let kp = tapectl::crypto::keys::generate_keypair();
    let home = TempDir::new().unwrap();
    let pub_file = home.path().join("original-escrow.age.pub");
    std::fs::write(&pub_file, format!("{}\n", kp.public_key)).unwrap();

    let out = run_tapectl(
        home.path(),
        &[
            "init",
            "--escrow-public-key",
            pub_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "init --escrow-public-key <file> failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("init --json stdout did not parse as whole JSON: {e}\n{stdout}")
    });
    assert_eq!(
        parsed["escrow_public_key"].as_str(),
        Some(kp.public_key.as_str())
    );

    let db_path = home.path().join(".tapectl").join("tapectl.db");
    let conn = tapectl::db::open(&db_path).expect("open the initialized db");
    let registered = tapectl::db::queries::escrow_public_key(&conn)
        .expect("query escrow_public_key")
        .expect("an escrow key should be registered");
    assert_eq!(registered, kp.public_key);
}

/// clap's `conflicts_with` must reject the combination before anything runs.
#[test]
fn init_rejects_escrow_public_key_together_with_no_escrow() {
    let kp = tapectl::crypto::keys::generate_keypair();
    let home = TempDir::new().unwrap();
    let out = run_tapectl(
        home.path(),
        &["init", "--no-escrow", "--escrow-public-key", &kp.public_key],
    );
    assert!(
        !out.status.success(),
        "clap should refuse --no-escrow together with --escrow-public-key"
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "clap arg-conflict errors exit 2: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let db_path = home.path().join(".tapectl").join("tapectl.db");
    assert!(
        !db_path.exists(),
        "a rejected init must create nothing: {} exists",
        db_path.display()
    );
}

/// A bad value must fail before any side effect — no half-initialised home
/// left behind to "delete it and start over" (the fallback this flag exists
/// to avoid needing).
#[test]
fn init_with_a_bad_escrow_public_key_creates_nothing() {
    let home = TempDir::new().unwrap();
    let out = run_tapectl(home.path(), &["init", "--escrow-public-key", "not-a-key"]);
    assert!(
        !out.status.success(),
        "init must refuse a value that is neither an age1... literal nor a readable .pub file"
    );
    let db_path = home.path().join(".tapectl").join("tapectl.db");
    assert!(
        !db_path.exists(),
        "a bad --escrow-public-key must leave nothing behind: {} exists",
        db_path.display()
    );
}

/// Item 336: the Heir Kit tells a rebuilt machine to derive the escrow
/// public key from the secret (`age-keygen -y escrow.key > escrow.pub`, one
/// `age1pq1…` line and a newline) and give the file, never the 1,959
/// characters typed. `key import --escrow` takes that file as `init` does.
#[test]
fn key_import_escrow_accepts_a_pub_file_as_age_keygen_writes_it() {
    let kp = tapectl::crypto::keys::generate_keypair();
    let home = TempDir::new().unwrap();
    let out = run_tapectl(home.path(), &["init", "--no-escrow"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_file = home.path().join("escrow.pub");
    std::fs::write(&pub_file, format!("{}\n", kp.public_key)).unwrap();
    let out = run_tapectl(
        home.path(),
        &["key", "import", "--escrow", pub_file.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "key import --escrow <file> failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let conn = tapectl::db::open(&home.path().join(".tapectl").join("tapectl.db")).unwrap();
    assert_eq!(
        tapectl::db::queries::escrow_public_key(&conn)
            .unwrap()
            .as_deref(),
        Some(kp.public_key.as_str())
    );
}

/// ADR-0005: exactly one escrow identity, ever. Adopting at init registers
/// it just as surely as `key generate --escrow`/`key import --escrow` would,
/// so a later `key import --escrow` must refuse exactly the same way.
#[test]
fn a_subsequent_key_import_escrow_is_refused_after_adopting_at_init() {
    let original = tapectl::crypto::keys::generate_keypair();
    let another = tapectl::crypto::keys::generate_keypair();
    let home = TempDir::new().unwrap();

    let init_out = run_tapectl(
        home.path(),
        &["init", "--escrow-public-key", &original.public_key],
    );
    assert!(
        init_out.status.success(),
        "init --escrow-public-key failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let import_out = run_tapectl(
        home.path(),
        &["key", "import", "--escrow", &another.public_key],
    );
    assert!(
        !import_out.status.success(),
        "key import --escrow must refuse once init has already adopted an escrow recipient"
    );
    assert!(
        String::from_utf8_lossy(&import_out.stderr).contains("already registered"),
        "expected the already-registered message, got: {}",
        String::from_utf8_lossy(&import_out.stderr)
    );
}

#[test]
fn parses_global_json_flag_before_and_after_subcommand() {
    // `--json` is declared `#[arg(long, global = true)]` on `Cli`, so clap
    // propagates it into every subcommand: both orderings must parse AND
    // both must land on the same top-level `cli.json` field. The process
    // smoke below invokes `audit --json` (flag last), so if propagation
    // ever regressed, that ordering would start silently emitting human
    // output instead of JSON — pin both sides explicitly.
    let before = Cli::try_parse_from(["tapectl", "--json", "audit"]).expect("--json before");
    assert!(before.json);
    let after = Cli::try_parse_from(["tapectl", "audit", "--json"]).expect("--json after");
    assert!(after.json);
}

#[test]
fn parses_audit_flags() {
    let cli = Cli::try_parse_from(["tapectl", "audit", "--action-plan", "--unit", "photos"])
        .expect("audit flags should parse");
    match cli.command {
        tapectl::cli::Commands::Audit { action_plan, unit } => {
            assert!(action_plan);
            assert_eq!(unit.as_deref(), Some("photos"));
        }
        _ => panic!("expected Audit"),
    }
}

#[test]
fn parses_db_fsck_repair_flag() {
    let cli = Cli::try_parse_from(["tapectl", "db", "fsck", "--repair"])
        .expect("db fsck --repair should parse");
    match cli.command {
        tapectl::cli::Commands::Db { command } => {
            assert!(matches!(
                command,
                tapectl::cli::DbCommands::Fsck { repair: true }
            ));
        }
        _ => panic!("expected Db"),
    }
}

#[test]
fn parses_config_check() {
    let cli =
        Cli::try_parse_from(["tapectl", "config", "check"]).expect("config check should parse");
    match cli.command {
        tapectl::cli::Commands::Config { command } => {
            assert!(matches!(command, tapectl::cli::ConfigCommands::Check));
        }
        _ => panic!("expected Config"),
    }
}

/// Issue #172's single most important check: `init` must not write a config
/// `tapectl` itself then refuses to load. Before this issue, `init` wrote six
/// keys (`logging.level`, `logging.format`, `labels.format`,
/// `packing.strategy`, `packing.fill_threshold`, `defaults.hash`) that
/// nothing read — harmless only because nothing validated them either. Now
/// that four of the six are deleted and `#[serde(deny_unknown_fields)]`
/// (issue #171) rejects any leftover, a fresh `init` writing even one of them
/// would make `tapectl` unable to read back its own freshly written config —
/// broken on first run. Both commands must exit 0, and the generated file
/// must carry `[logging]` (wired, so it stays) but none of the four deleted
/// sections/keys.
#[test]
fn init_config_show_roundtrip_exits_zero_with_no_deleted_keys() {
    let home = TempDir::new().expect("tempdir");

    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "tapectl init failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    let show_out = run_tapectl(home.path(), &["config", "show"]);
    assert!(
        show_out.status.success(),
        "tapectl config show failed on init's own config: stdout={}\nstderr={}",
        String::from_utf8_lossy(&show_out.stdout),
        String::from_utf8_lossy(&show_out.stderr)
    );

    let shown = String::from_utf8_lossy(&show_out.stdout);
    assert!(shown.contains("[logging]"), "{shown}");
    assert!(shown.contains("level = \"warn\""), "{shown}");
    assert!(shown.contains("format = \"full\""), "{shown}");
    for dead in [
        "[packing]",
        "[labels]",
        "strategy",
        "fill_threshold",
        // The key `hash`, not `[staging] hash_threads` (issue #366).
        "\nhash =",
    ] {
        assert!(
            !shown.contains(dead),
            "init's config still writes deleted key/section {dead:?}:\n{shown}"
        );
    }
}

/// Issue #345: `init` serialised the two empty arrays as inline keys,
/// `collections = []` and `archive_sets = []`, so appending the documented
/// `[[collections]]` / `[[archive_sets]]` table made the file a duplicate
/// key and every command stopped loading it. The operator's move — append
/// a table to a fresh config — must just work.
#[test]
fn a_collections_or_archive_sets_table_appended_to_a_fresh_init_config_loads() {
    let home = TempDir::new().expect("tempdir");
    let init_out = run_tapectl(home.path(), &["init", "--no-escrow"]);
    assert!(
        init_out.status.success(),
        "tapectl init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let cfg_path = home.path().join(".tapectl").join("config.toml");
    let written = std::fs::read_to_string(&cfg_path).unwrap();
    for stub in ["collections = []", "archive_sets = []"] {
        assert!(
            !written.contains(stub),
            "init still writes {stub:?}, which a later table collides with:\n{written}"
        );
    }

    let root = TempDir::new().unwrap();
    let appended = format!(
        "{written}\n[[collections]]\nname = \"media\"\nroot = \"{}\"\ntenant = \"media\"\n\
         unit_depth = 1\n\n[[archive_sets]]\nname = \"cold\"\nmin_copies = 3\n",
        root.path().display()
    );
    std::fs::write(&cfg_path, appended).unwrap();

    let check = run_tapectl(home.path(), &["config", "check"]);
    assert!(
        check.status.success(),
        "config check refused a fresh config with one table appended: stdout={}\nstderr={}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(stdout.contains("config: valid"), "{stdout}");
}

/// Issue #348 (CTO ruling 2026-09-28): `init` writes the renamed `[defaults]`
/// keys `min_copies` / `min_locations`, and a config still carrying the old
/// `*_for_tape_only` names is refused by `config check` as an unknown key
/// (ADR-0012 item 258(d): 2.0 keeps no remediation text for a 1.x key).
#[test]
fn init_writes_min_copies_and_min_locations_and_the_old_names_are_refused() {
    let home = TempDir::new().expect("tempdir");
    let init_out = run_tapectl(home.path(), &["init", "--no-escrow"]);
    assert!(
        init_out.status.success(),
        "tapectl init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cfg_path = home.path().join(".tapectl").join("config.toml");
    let written = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(written.contains("\nmin_copies = 2\n"), "{written}");
    assert!(written.contains("\nmin_locations = 2\n"), "{written}");
    assert!(!written.contains("_for_tape_only"), "{written}");

    let old = written
        .replace("\nmin_copies = 2\n", "\nmin_copies_for_tape_only = 2\n")
        .replace(
            "\nmin_locations = 2\n",
            "\nmin_locations_for_tape_only = 2\n",
        );
    std::fs::write(&cfg_path, old).unwrap();
    let check = run_tapectl(home.path(), &["config", "check"]);
    assert!(
        !check.status.success(),
        "a config with the pre-#348 names must not pass config check"
    );
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert!(stdout.contains("config: INVALID"), "{stdout}");
    assert!(
        stdout.contains("unknown field `min_copies_for_tape_only`"),
        "the old name must be refused as unknown: {stdout}"
    );
    assert!(
        stdout.contains("unknown key: defaults.min_locations_for_tape_only"),
        "{stdout}"
    );
    assert!(!stdout.contains("renamed"), "{stdout}");
}

/// Acceptance criterion (issue #172): "`logging.level = \"debug\"` actually
/// changes the emitted level". Exercised against the real binary rather than
/// only the pure `LoggingConfig::tracing_level` unit test in `config.rs`, to
/// prove the wiring reaches an installed subscriber end to end — via
/// `config show`, so nothing here touches a write/restore/tape path.
#[test]
fn logging_level_debug_surfaces_the_wiring_debug_line() {
    let home = TempDir::new().expect("tempdir");
    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(init_out.status.success());

    let config_path = home.path().join(".tapectl").join("config.toml");
    let default_config = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        default_config.contains("level = \"warn\""),
        "fixture assumption broken — init no longer writes level = \"warn\":\n{default_config}"
    );

    // Default level (warn): the DEBUG "loaded config" line from main.rs must
    // not appear.
    let quiet = run_tapectl(home.path(), &["config", "show"]);
    assert!(quiet.status.success());
    assert!(
        !String::from_utf8_lossy(&quiet.stderr).contains("loaded config"),
        "default logging.level = \"warn\" should not surface the debug line: {:?}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    // Raise logging.level to "debug" in the config init just wrote.
    std::fs::write(
        &config_path,
        default_config.replace("level = \"warn\"", "level = \"debug\""),
    )
    .unwrap();

    let debug_run = run_tapectl(home.path(), &["config", "show"]);
    assert!(debug_run.status.success());
    assert!(
        String::from_utf8_lossy(&debug_run.stderr).contains("loaded config"),
        "logging.level = \"debug\" should surface the debug line: {:?}",
        String::from_utf8_lossy(&debug_run.stderr)
    );
}

/// Issue #357: log output captured to a file, a pipe or a transcript must
/// not carry raw ANSI colour codes. `Command::output` pipes stderr, so it is
/// not a terminal here — the subscriber has to notice that on its own.
/// `NO_COLOR` is removed so the test proves the terminal check, not the
/// variable (tracing-subscriber already honours `NO_COLOR` by itself).
#[test]
fn logs_are_uncoloured_when_stderr_is_not_a_terminal() {
    let home = TempDir::new().expect("tempdir");
    assert!(run_tapectl(home.path(), &["init"]).status.success());

    let out = cli::tapectl(home.path())
        .args(["--verbose", "config", "show"])
        .env_remove("NO_COLOR")
        .output()
        .expect("failed to spawn tapectl binary");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Positive control: a log line was actually written, so "no escape
    // byte" cannot pass by there being no log output at all.
    assert!(
        stderr.contains("loaded config"),
        "--verbose should surface the debug line: {stderr:?}"
    );
    assert!(
        !stderr.contains('\u{1b}'),
        "stderr is a pipe, so the log must carry no ANSI escapes: {stderr:?}"
    );
}

/// End-to-end process smoke: init -> audit --json -> config check --json
/// -> db fsck, entirely inside a throwaway HOME.
///
/// This is the load-bearing test for issue #44 — see the negative-control
/// evidence in the commit/PR description: a stray `println!` after any
/// `--json` block, or a change that makes `db fsck` exit 0 on a genuine
/// integrity failure, must turn this test red.
#[test]
fn cli_smoke_sequence_against_a_throwaway_home() {
    let home = TempDir::new().expect("tempdir");

    // 1. init
    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    // Positive proof the redirect actually worked — init must have written
    // under the throwaway HOME, not the operator's real one. An
    // exit-code-only assertion would pass just as happily if HOME were
    // silently ignored.
    let db_path = home.path().join(".tapectl").join("tapectl.db");
    assert!(
        db_path.exists(),
        "expected {} to exist after init — HOME redirect did not take effect",
        db_path.display()
    );

    // 2. audit --json — must be clean (exit 0) on a freshly initialized,
    // unit-less database, and stdout must be *pure* JSON (issue #56 defect
    // shape: a println! human trailer alongside the JSON payload).
    let audit_out = run_tapectl(home.path(), &["audit", "--json"]);
    assert_eq!(
        audit_out.status.code(),
        Some(0),
        "audit --json on a clean fresh db should exit 0: stderr={}",
        String::from_utf8_lossy(&audit_out.stderr)
    );
    let audit_stdout = String::from_utf8_lossy(&audit_out.stdout);
    serde_json::from_str::<serde_json::Value>(&audit_stdout).unwrap_or_else(|e| {
        panic!("audit --json stdout did not parse as pure JSON: {e}\nstdout={audit_stdout:?}")
    });

    // 3. config check --json — same pure-JSON requirement.
    let config_out = run_tapectl(home.path(), &["config", "check", "--json"]);
    assert!(
        config_out.status.success(),
        "config check --json failed: stderr={}",
        String::from_utf8_lossy(&config_out.stderr)
    );
    let config_stdout = String::from_utf8_lossy(&config_out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&config_stdout).unwrap_or_else(|e| {
        panic!(
            "config check --json stdout did not parse as pure JSON: {e}\nstdout={config_stdout:?}"
        )
    });
    assert_eq!(parsed["valid"], serde_json::json!(true));

    // 3b. issue #62 depth checks: the new fields must be present and the
    // whole payload must still parse as one JSON object (the #56 defect
    // class — a stray println! outside the json branch corrupts the
    // stream) with the exit code unchanged (asserted above via
    // `.success()`, i.e. still 0 with these fields added).
    assert!(
        parsed.get("tar").is_some(),
        "config check --json missing 'tar' depth-check field: {parsed}"
    );
    assert!(
        parsed.get("staging").is_some(),
        "config check --json missing 'staging' depth-check field: {parsed}"
    );
    assert!(
        parsed.get("tape_devices").is_some(),
        "config check --json missing 'tape_devices' field: {parsed}"
    );
    assert!(
        parsed.get("decorative_keys").is_some(),
        "config check --json missing 'decorative_keys' field: {parsed}"
    );
    // Issue #97: the pre-existing-unsupported-compression advisory field
    // must be present (empty here — a fresh db has no archive_sets rows)
    // and, per its contract, must never affect the exit code (already
    // asserted above via `.success()`).
    assert_eq!(
        parsed.get("unsupported_compression"),
        Some(&serde_json::json!([])),
        "config check --json missing/non-empty 'unsupported_compression' field on a fresh db: {parsed}"
    );
    // A fresh init's tar is the bare, PATH-resolved "tar" (D11). GNU tar at
    // the writer's floor is on PATH for this suite (tests/test_dependencies.rs),
    // and `config check` probes it as `stage create` does, so it must pass.
    assert_eq!(
        parsed["tar"]["status"],
        serde_json::json!("ok"),
        "expected a fresh init's default tar.binary ('tar') to pass the probe: {parsed}"
    );
    assert!(
        parsed["tar"]["path"]
            .as_str()
            .is_some_and(|p| p.starts_with('/')),
        "expected config check to report the PATH-resolved absolute path, not the bare name: {parsed}"
    );

    // 4. db fsck — a clean fresh db must exit 0. (#45 fixed fsck so it
    // cannot exit 0 while reporting a real integrity failure or issues;
    // this pins the healthy-path exit code so a regression that makes
    // fsck *always* report success, healthy or not, would not be masked by
    // only ever testing the failure path.)
    let fsck_out = run_tapectl(home.path(), &["db", "fsck"]);
    assert_eq!(
        fsck_out.status.code(),
        Some(0),
        "db fsck on a clean fresh db should exit 0: stdout={}\nstderr={}",
        String::from_utf8_lossy(&fsck_out.stdout),
        String::from_utf8_lossy(&fsck_out.stderr)
    );
}

/// Issue #271's populated-case companion: `volume plan --json` must ALSO
/// parse as whole JSON once something is staged -- the JSON arm never
/// resolves an LTO backend (only the human "estimated tapes" line does,
/// via `resolve_lto_backend`), so a fresh home with no `[[backends.lto]]`
/// configured is fine here. Seeds one `staged` stage_set directly (no tar,
/// no encryption) since `volume plan` only ever reads the DB.
#[test]
fn volume_plan_json_parses_with_one_staged_unit() {
    let home = TempDir::new().expect("tempdir");
    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "tapectl init failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    let db_path = home.path().join(".tapectl").join("tapectl.db");
    let conn = tapectl::db::open(&db_path).expect("open db to seed a staged unit");
    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
        [],
    )
    .expect("insert tenant");
    let tenant_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, current_path, status)
         VALUES ('u1', 'photos', ?1, '/tmp/photos', 'active')",
        params![tenant_id],
    )
    .expect("insert unit");
    let unit_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
         VALUES (?1, 1, 'staged', '/tmp/photos', 1, 32)",
        params![unit_id],
    )
    .expect("insert snapshot");
    let snapshot_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices, total_encrypted_size)
         VALUES (?1, 'staged', 524288, 1, 32)",
        params![snapshot_id],
    )
    .expect("insert stage_set");
    let paths = ["a.jpg", "album/b.jpg", "album/c.jpg"];
    tapectl::db::files::insert_version(
        &conn,
        snapshot_id,
        paths.iter().map(|p| {
            Ok(tapectl::db::files::FileEntry {
                path: p.to_string(),
                kind: tapectl::db::files::FileKind::Regular,
                size_bytes: 10,
                mtime_ns: None,
                sha256: None,
                link_target: None,
            })
        }),
    )
    .expect("insert paths");
    drop(conn);

    let out = run_tapectl(home.path(), &["volume", "plan", "--json"]);
    assert!(
        out.status.success(),
        "tapectl volume plan --json failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("volume plan --json stdout did not parse as whole JSON: {e}\n{stdout}")
    });
    // ADR-0012 item 220 (OQ26): the staged unit's copy floor, the default
    // `min_copies`, not one copy.
    assert_eq!(parsed["copies"], serde_json::json!(2));
    assert_eq!(parsed["copies_from"], "copy floor");
    assert_eq!(parsed["copy_floor_unit"], "photos");
    assert_eq!(parsed["total_slices"], serde_json::json!(1));
    assert_eq!(parsed["total_bytes"], serde_json::json!(32));
    let units = parsed["units"].as_array().expect("units must be an array");
    assert_eq!(units.len(), 1, "{units:?}");
    assert_eq!(units[0]["unit"], "photos");
    // #418 R4: the cross-volume index this write would put in each copy of
    // the envelopes - an estimate that counts the one unit's one version, its
    // three paths, and the envelope backups' doubling.
    let index = parsed["index_bytes"]
        .as_i64()
        .expect("index_bytes is a number");
    let paths_text_min: i64 = paths.iter().map(|p| p.len() as i64).sum();
    assert!(
        index > paths_text_min,
        "{index} bytes cannot hold the three paths"
    );
    assert_eq!(parsed["index_bytes_on_tape"], serde_json::json!(2 * index));
}

/// Calling `db fsck` before `init` must fail loudly (non-zero exit), not
/// silently report success against a database that doesn't exist yet.
/// A cheap companion to the exit-code pin above: this is the "never exits
/// 0 on failure" side, exercised without needing to corrupt a real db.
#[test]
fn db_fsck_before_init_is_not_a_silent_success() {
    let home = TempDir::new().expect("tempdir");
    let out = run_tapectl(home.path(), &["db", "fsck"]);
    assert_ne!(
        out.status.code(),
        Some(0),
        "db fsck against an uninitialized home must not exit 0"
    );
}

/// Issue #233's exact chicken-and-egg defect, exercised through the real
/// binary — not the lib's `#[cfg(test)]` fixtures, which are invisible from
/// here (see this file's header comment).
///
/// `.foreign_key_check()` runs `PRAGMA foreign_key_check` with no table
/// argument — i.e. whole-database — so a pre-existing orphan ANYWHERE makes
/// `db::open`'s `migrate()` call fail the instant any pending migration
/// carrying the check runs. That failure sits behind `main.rs`'s single
/// shared `db::open()` gate, ahead of every command dispatch, including
/// `db fsck --repair` — the one command that deletes orphans. This builds a
/// catalog at the baseline carrying one dangling `units.tenant_id`, and runs
/// the binary with `TAPECTL_TEST_PENDING_MIGRATION` set
/// (`db::PENDING_TEST_MIGRATION_ENV`), which gives a debug build one more,
/// empty, migration with the check: with one baseline schema there is no
/// real migration left to be behind on (T3.1 step 6).
///
/// Negative control (pre-fix): `db fsck --repair` exits non-zero with a
/// migration/foreign-key error and never runs the repair at all — the
/// database is left exactly as broken as it started.
#[test]
fn issue_233_db_fsck_repair_can_fix_a_database_ordinary_commands_refuse_to_open() {
    let home = TempDir::new().expect("tempdir");

    // `init` first, to get a real `config.toml`, directory tree and catalog
    // the way an operator's `~/.tapectl` would have them.
    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    // Plant one orphan row the way issue #104's fsck tests do: FK
    // enforcement OFF for the insert, back ON afterward (re-enabling the
    // pragma does not retroactively validate rows already there).
    let db_path = home.path().join(".tapectl").join("tapectl.db");
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open the catalog");
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u-orphan', 'orphan-unit', 99999, 'mtime_size', 1, 'active')",
            [],
        )
        .expect("plant the orphan row");
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    }
    let behind = |args: &[&str]| {
        cli::tapectl(home.path())
            .args(args)
            .env(tapectl::db::PENDING_TEST_MIGRATION_ENV, "1")
            .output()
            .expect("failed to spawn tapectl binary")
    };

    // Positive control: an ordinary command, one migration behind, is
    // refused by the orphan.
    let refused = behind(&["db", "stats"]);
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("db fsck --repair"),
        "the orphan must block an ordinary command: stdout={}\nstderr={}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );

    // 2.6.0 (install plan 7.1): the catalog was copied before the migration
    // was tried, and the command said where.
    let copy = home.path().join(".tapectl/tapectl.db.before-schema-2");
    assert!(copy.is_file());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains(copy.to_str().unwrap()),
        "stderr={}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // What the refusal says to run first opens the same catalog, names the
    // row, and changes nothing.
    let looked = behind(&["db", "fsck"]);
    let said = String::from_utf8_lossy(&looked.stdout);
    assert_eq!(looked.status.code(), Some(1), "{said}");
    assert!(said.contains("1 row in units"), "{said}");
    assert!(said.contains("has not finished migrating"), "{said}");

    // The repair asks before it deletes: with nobody to answer and no
    // `--yes` it refuses, names the row, and deletes nothing.
    let asked = behind(&["db", "fsck", "--repair", "--json"]);
    let said = String::from_utf8_lossy(&asked.stderr);
    assert_eq!(asked.status.code(), Some(2), "{said}");
    assert!(
        said.contains("unit orphan-unit itself (its tenant's row is gone)"),
        "{said}"
    );
    assert!(said.contains("Nothing was changed"), "{said}");
    let doc: serde_json::Value = serde_json::from_slice(&asked.stdout).expect("one document");
    assert_eq!(doc["refused"], true, "{doc}");
    assert_eq!(doc["repaired"], 0, "{doc}");
    let kept: i64 = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM units", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1, "a refused repair deletes nothing");

    // THE assertion that is red before the fix: `db fsck --repair` must be
    // able to open and fix this database even though it is behind head and
    // carrying an orphan that would otherwise block every command,
    // including this one.
    let repair_out = behind(&["db", "fsck", "--repair", "--yes"]);
    assert!(
        matches!(repair_out.status.code(), Some(0) | Some(1)),
        "db fsck --repair must not exit with the ERROR code for a database it just fixed \
         (0=clean, 1=warning, 2=violation): stdout={}\nstderr={}",
        String::from_utf8_lossy(&repair_out.stdout),
        String::from_utf8_lossy(&repair_out.stderr)
    );
    let repair_stdout = String::from_utf8_lossy(&repair_out.stdout);
    assert!(
        repair_stdout.contains("repaired=1"),
        "expected the one planted orphan to be repaired: stdout={repair_stdout}\nstderr={}",
        String::from_utf8_lossy(&repair_out.stderr)
    );
    // Issue #233 step 3: a repair that ran against an unmigrated database
    // (this one never called `migrate()` — see `db::open_for_repair`) must
    // say so, not just report "repaired=1" and leave the operator to
    // discover the still-pending migration on the next command themselves.
    assert!(
        repair_stdout.contains("has not finished migrating"),
        "a repair against an unmigrated database must say so (issue #233 step 3): \
         stdout={repair_stdout}"
    );

    // And now that it is repaired, an ordinary command must succeed --
    // proving the very next `db::open()` completed the migration the
    // repair connection deliberately never ran.
    let stats_out = behind(&["db", "stats"]);
    assert!(
        stats_out.status.success(),
        "an ordinary command must succeed against the now-repaired database: \
         stdout={}\nstderr={}",
        String::from_utf8_lossy(&stats_out.stdout),
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let version: i64 = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        version, 3,
        "the pending migration ran once the orphan was gone"
    );
}

/// Issue #61: `db export` must emit one complete JSON document — schema
/// version plus every table — to stdout, not the old seven hardcoded
/// per-table counts. Cheap on purpose (init + one tenant only): the point
/// is proving the whole-stdout-parses and shape-present properties, not
/// exercising a large table.
#[test]
fn db_export_emits_one_parseable_json_document() {
    let home = TempDir::new().expect("tempdir");

    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: stderr={}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let tenant_out = run_tapectl(home.path(), &["tenant", "add", "acme"]);
    assert!(
        tenant_out.status.success(),
        "tenant add failed: stderr={}",
        String::from_utf8_lossy(&tenant_out.stderr)
    );

    let export_out = run_tapectl(home.path(), &["db", "export"]);
    assert_eq!(
        export_out.status.code(),
        Some(0),
        "db export should exit 0: stderr={}",
        String::from_utf8_lossy(&export_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&export_out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("db export stdout did not parse as one JSON document: {e}\nstdout={stdout:?}")
    });

    assert!(
        parsed.get("schema_version").is_some(),
        "db export JSON missing 'schema_version': {parsed}"
    );
    let tables = parsed
        .get("tables")
        .unwrap_or_else(|| panic!("db export JSON missing 'tables': {parsed}"));
    assert!(
        tables.get("tenants").is_some(),
        "db export 'tables' missing 'tenants': {tables}"
    );
    let tenants = tables["tenants"].as_array().expect("tenants is an array");
    assert!(
        tenants.iter().any(|row| row["name"] == "acme"),
        "expected tenant 'acme' in exported tenants table: {tenants:?}"
    );
}

// ---------------------------------------------------------------------
// Issue #98: two-real-process concurrency tests for the stage_create flock.
//
// A same-process test with two `Connection`s would prove nothing about
// process death — the kernel only releases a `flock` when the *process*
// holding it exits, so these tests spawn the real binary as a genuine
// child process, kill (or leave running) that child, and observe the
// effect from a second, independent `tapectl` invocation / DB connection.
// ---------------------------------------------------------------------

/// Bring up a throwaway `HOME` far enough to run `stage create`: init,
/// operator tenant already created by `init`, a fresh tenant + key, a unit
/// pointing at `source_dir`, and one snapshot of it. Also repoints
/// `config.toml`'s `staging.directory` at `staging_dir` — `init` creates
/// `<home>/staging` (issue #140), and this test wants its own tmpdir so the
/// staged bytes land where the test can see and clean them.
///
/// Returns the unit name to pass to `stage create`.
fn prepare_home_for_staging(
    home: &std::path::Path,
    source_dir: &std::path::Path,
    staging_dir: &std::path::Path,
) -> String {
    // Fail FAST if tar is missing (issue #43). Without this, `stage create`
    // dies immediately but the callers' `poll_stage_set_status` sits out its
    // full 60-second timeout first, so a tar-less machine pays two silent
    // 60s hangs before seeing an error that never names tar.
    // `tests/test_dependencies.rs` reports the dependency properly; this is
    // only here so these two tests fail in milliseconds rather than minutes.
    assert!(
        Command::new("tar")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        "`tar` not on PATH — see tests/test_dependencies.rs for what this costs"
    );

    // `init --no-escrow`: this flow registers the escrow recipient explicitly
    // below (to exercise `key generate --escrow`), so opt out of init's default
    // creation (issue #115 / CTO 2026-09-10) to avoid a double-registration.
    let init_out = run_tapectl(home, &["init", "--no-escrow"]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    // Repoint staging.directory at our own TempDir before anything stages.
    // `Config::default`'s tar.binary is the bare, PATH-resolved "tar" (D11),
    // which already works on this box; TAPECTL_TEST_TAR_BIN lets a caller
    // override it to an explicit path instead.
    let config_path = home.join(".tapectl").join("config.toml");
    let mut cfg = tapectl::config::Config::load(&config_path).expect("load freshly-init'd config");
    cfg.staging.directory = staging_dir.to_string_lossy().to_string();
    cfg.tar.binary = std::env::var("TAPECTL_TEST_TAR_BIN").unwrap_or_else(|_| "tar".to_string());
    cfg.save(&config_path).expect("save repointed config");

    // `tenant add` already generates a keypair automatically (see
    // `TenantCommands::Add`'s own doc comment) — no separate `key generate`
    // needed, and calling one anyway would collide on the default alias.
    let tenant_out = run_tapectl(home, &["tenant", "add", "acme"]);
    assert!(
        tenant_out.status.success(),
        "tenant add failed: {}",
        String::from_utf8_lossy(&tenant_out.stderr)
    );

    // Issue #115 / ADR-0005: `stage create` now refuses without a registered
    // escrow recipient, because slices staged before one exists are exactly
    // the material the escrow line is supposed to be able to open — and
    // `volume write` refuses them too. Not fixture decoration: this is the
    // state every real staging run requires. `init` above created the
    // operator tenant this key hangs off, and `--escrow` prints the secret
    // once to stdout (a throwaway HOME here) rather than storing it.
    let escrow_out = run_tapectl(home, &["key", "generate", "--escrow"]);
    assert!(
        escrow_out.status.success(),
        "key generate --escrow failed: {}",
        String::from_utf8_lossy(&escrow_out.stderr)
    );

    let unit_name = "unit1";
    let unit_out = run_tapectl(
        home,
        &[
            "unit",
            "init",
            &source_dir.to_string_lossy(),
            "--tenant",
            "acme",
            "--name",
            unit_name,
        ],
    );
    assert!(
        unit_out.status.success(),
        "unit init failed: {}",
        String::from_utf8_lossy(&unit_out.stderr)
    );

    let snap_out = run_tapectl(home, &["snapshot", "create", unit_name]);
    assert!(
        snap_out.status.success(),
        "snapshot create failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );

    unit_name.to_string()
}

/// A source directory with one large-ish, incompressible file — big enough
/// that `stage create`'s sha256 validation + tar run take a real,
/// observable amount of wall-clock time, giving the polling loops below a
/// wide window to catch the process mid-flight. Zero-filled data compresses
/// to nothing and would race tar to completion in milliseconds; pseudo-random
/// bytes don't.
fn make_slow_source_dir() -> tempfile::TempDir {
    use std::io::Write;
    let dir = tempfile::TempDir::new().expect("source tempdir");
    let path = dir.path().join("bulk.bin");
    let mut f = std::fs::File::create(&path).expect("create bulk file");
    let mut buf = vec![0u8; 1024 * 1024];
    for i in 0..250 {
        // A cheap, non-cryptographic fill that isn't just zeros or a
        // repeating byte (both of which compression would flatten to
        // near-nothing): vary the byte value per megabyte per offset.
        for (j, b) in buf.iter_mut().enumerate() {
            *b = ((i * 2654435761u64 + j as u64) % 251) as u8;
        }
        f.write_all(&buf).expect("write bulk chunk");
    }
    dir
}

/// Poll `stage_sets` (via a fresh, independent `rusqlite::Connection` — a
/// second process's-eye view of the same DB, not the harness's own
/// `tapectl::db::open`, which would run the sweep itself) until a row
/// reaches `want_status`, returning `(stage_set_id, staging_path_of_slice_1)`
/// once found. Bounded by `timeout`; panics with a clear message on
/// expiry rather than hanging the suite.
fn poll_stage_set_status(
    db_path: &std::path::Path,
    want_status: &str,
    timeout: std::time::Duration,
) -> i64 {
    let start = std::time::Instant::now();
    loop {
        if let Ok(conn) = rusqlite::Connection::open(db_path) {
            let row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT id, status FROM stage_sets ORDER BY id DESC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if let Some((id, status)) = row {
                if status == want_status {
                    return id;
                }
            }
        }
        if start.elapsed() > timeout {
            panic!(
                "timed out after {:?} waiting for a stage_sets row at status='{want_status}'",
                timeout
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Poll `staging_dir` until at least one `.tar.age` slice appears — proof
/// tar has actually started producing output, not just that `stage_create`
/// got as far as its initial INSERT. Bounded by `timeout`. (The slice being
/// written is ciphertext, issue #370.)
fn poll_for_any_slice_file(
    staging_dir: &std::path::Path,
    timeout: std::time::Duration,
) -> std::path::PathBuf {
    let start = std::time::Instant::now();
    loop {
        if let Ok(entries) = std::fs::read_dir(staging_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".tar.age") {
                    return entry.path();
                }
            }
        }
        if start.elapsed() > timeout {
            panic!(
                "timed out after {:?} waiting for a .tar.age file to appear under {}",
                timeout,
                staging_dir.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// SIGKILL a child by pid via the system `kill` utility — deliberately NOT
/// `nix::sys::signal::kill` (the `nix` crate here has no `signal` feature
/// enabled, and issue #98's guardrails forbid adding one).
fn sigkill(pid: u32) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("failed to invoke kill(1)");
    assert!(status.success(), "kill -KILL {pid} failed");
}

/// Test A (issue #98): a stage crashed by SIGKILL is detected as such by
/// the next `db::open()` sweep — its row moves 'staging' -> 'failed' — and
/// `stage clean` then removes the half-written slice it left behind.
#[test]
fn crashed_stage_is_detected_and_then_cleanable() {
    let home = TempDir::new().expect("home tempdir");
    let staging_dir = TempDir::new().expect("staging tempdir");
    let source_dir = make_slow_source_dir();

    let unit_name = prepare_home_for_staging(home.path(), source_dir.path(), staging_dir.path());
    let db_path = home.path().join(".tapectl").join("tapectl.db");

    let mut child = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["stage", "create", &unit_name])
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn stage create");

    // Precondition 1: the row exists and is 'staging' — proves the INSERT
    // + flock + COMMIT sequence has happened.
    poll_stage_set_status(&db_path, "staging", std::time::Duration::from_secs(60));
    // Precondition 2: tar has actually produced output — gives `stage
    // clean`'s prefix scan something real to find and remove.
    let slice_file =
        poll_for_any_slice_file(staging_dir.path(), std::time::Duration::from_secs(60));
    assert!(slice_file.exists());

    sigkill(child.id());
    let _ = child.wait();

    // Trigger the sweep via any other command's `db::open()`.
    let status_out = run_tapectl(home.path(), &["stage", "list"]);
    assert!(
        status_out.status.success(),
        "staging status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM stage_sets ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        status, "failed",
        "a SIGKILLed stage must be swept to 'failed' by the next db::open()"
    );
    drop(conn);

    assert!(
        slice_file.exists(),
        "the sweep must mark status only, never touch files"
    );

    let clean_out = run_tapectl(home.path(), &["stage", "clean"]);
    assert!(
        clean_out.status.success(),
        "stage clean failed: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );
    assert!(
        !slice_file.exists(),
        "stage clean must remove the crashed stage's half-written slice"
    );
}

/// Test B (issue #98) — the safety property: a LIVE stage (still running,
/// lock held) must NOT be disturbed by a concurrent read-only command's
/// `db::open()` sweep. Its row must stay 'staging' and its files must stay
/// on disk.
#[test]
fn live_stage_is_not_disturbed_by_a_concurrent_read_only_command() {
    let home = TempDir::new().expect("home tempdir");
    let staging_dir = TempDir::new().expect("staging tempdir");
    let source_dir = make_slow_source_dir();

    let unit_name = prepare_home_for_staging(home.path(), source_dir.path(), staging_dir.path());
    let db_path = home.path().join(".tapectl").join("tapectl.db");

    let mut child = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["stage", "create", &unit_name])
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn stage create");

    poll_stage_set_status(&db_path, "staging", std::time::Duration::from_secs(60));
    let slice_file =
        poll_for_any_slice_file(staging_dir.path(), std::time::Duration::from_secs(60));
    assert!(slice_file.exists());

    // The live stage is still running (never killed) — run a read-only
    // command in a second, independent process while it's in flight.
    let report_out = run_tapectl(home.path(), &["db", "fsck"]);
    assert!(
        report_out.status.success(),
        "db fsck failed: {}",
        String::from_utf8_lossy(&report_out.stderr)
    );

    // The safety assertion: the live stage's row and files must be
    // untouched by that concurrent sweep.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM stage_sets ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    assert_eq!(
        status, "staging",
        "a live stage's row must not be marked 'failed' by a concurrent sweep"
    );
    assert!(
        slice_file.exists(),
        "a live stage's files must not be touched by a concurrent sweep"
    );

    // Clean up: this test never needs the child to finish, and must not
    // leak it. Kill it now that the assertions are done.
    sigkill(child.id());
    let _ = child.wait();
}

/// `stage clean --json` (issue #95) must emit *pure* JSON (issue #56
/// defect shape) that includes the new session-dir/lockfile reclamation
/// counters, on a freshly initialized database with nothing to clean.
#[test]
fn staging_clean_json_is_pure_and_reports_session_and_lockfile_counters() {
    let home = TempDir::new().expect("home tempdir");

    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: stderr={}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let clean_out = run_tapectl(home.path(), &["stage", "clean", "--json"]);
    assert!(
        clean_out.status.success(),
        "stage clean --json failed: stderr={}",
        String::from_utf8_lossy(&clean_out.stderr)
    );

    // Parse the WHOLE stdout — a stray println! trailer alongside the JSON
    // payload must fail this, per the #56 defect class.
    let stdout = String::from_utf8_lossy(&clean_out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("stage clean --json stdout did not parse as pure JSON: {e}\nstdout={stdout:?}")
    });

    for key in [
        "sets_cleaned",
        "files_removed",
        "bytes_freed",
        "errors",
        "session_dirs_reclaimed",
        "session_dirs_retained",
        "session_dirs_orphaned",
        "lockfiles_reclaimed",
    ] {
        assert!(
            parsed.get(key).is_some(),
            "stage clean --json missing key '{key}': {parsed}"
        );
    }
    assert_eq!(parsed["session_dirs_reclaimed"], 0);
    assert_eq!(parsed["lockfiles_reclaimed"], 0);
}

// --- issue #109: --home vs --config ------------------------------------

/// `--home` selects the archive. The database must land under it, not under
/// `$HOME/.tapectl` — that is the whole point of the flag.
#[test]
fn home_flag_places_the_database_under_the_given_directory() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["--home", archive.path().to_str().unwrap(), "init"])
        .env("HOME", real_home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TAPECTL_HOME")
        .output()
        .expect("spawn");
    assert!(
        out.status.success(),
        "init --home failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        archive.path().join("tapectl.db").exists(),
        "--home must place the database in the named directory"
    );
    // And it must NOT have touched the real home — an exit-code-only
    // assertion would pass just as happily if it had.
    assert!(
        !real_home.path().join(".tapectl/tapectl.db").exists(),
        "--home must not fall back to $HOME/.tapectl"
    );
}

/// `TAPECTL_HOME` does the same thing, so a shell can export it once.
#[test]
fn tapectl_home_env_var_is_honoured() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["init"])
        .env("HOME", real_home.path())
        .env("TAPECTL_HOME", archive.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("spawn");
    assert!(out.status.success());
    assert!(archive.path().join("tapectl.db").exists());
    assert!(!real_home.path().join(".tapectl/tapectl.db").exists());
}

/// The compatibility guarantee. `--config` alone still relocates the whole
/// home to the config file's parent — every harness relied on that, and
/// breaking it would mean a script using `--config` for isolation silently
/// starts writing to the operator's REAL archive. It warns now, but it works.
#[test]
fn config_alone_still_relocates_the_home_and_says_so() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");
    let cfg = archive.path().join("config.toml");

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["--config", cfg.to_str().unwrap(), "init"])
        .env("HOME", real_home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TAPECTL_HOME")
        .output()
        .expect("spawn");
    assert!(
        out.status.success(),
        "the legacy --config behaviour must keep working: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        archive.path().join("tapectl.db").exists(),
        "--config alone must still derive the home from the config's parent"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--home"),
        "the surprising behaviour must announce itself and name the fix; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--home` plus `--config` is unambiguous, so it must NOT warn — otherwise
/// the warning becomes noise on the very invocation that got it right.
#[test]
fn home_plus_config_does_not_warn() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args([
            "--home",
            archive.path().to_str().unwrap(),
            "--config",
            archive.path().join("config.toml").to_str().unwrap(),
            "init",
        ])
        .env("HOME", real_home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TAPECTL_HOME")
        .output()
        .expect("spawn");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("without --home"),
        "an explicit --home must not trigger the deprecation warning; stderr={stderr}"
    );
}

/// Issue #173's whole defect, as a negative control: before the fix, EVERY
/// one of these four tests failed the same way — `tapectl` (via `main.rs`'s
/// common dispatch, which loads the config strictly before any subcommand
/// runs at all) aborted with a bare `error: failed to load config: ...` at
/// exit 2, and `config check`'s own body — the `Check` arm in
/// `cli::config::run` — never ran, `--json` included. `config check` is now
/// dispatched before that strict load and reports every problem it finds
/// via its own lenient parse path (`policy::lenient_config`).
fn config_toml_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".tapectl").join("config.toml")
}

/// Parse `stdout` as one JSON object, the way `--json config check` must
/// always produce — on a valid config as much as a broken one (issue #173
/// fix item 3: "Keep `--json` — it must emit its object on a broken config,
/// not a bare error string").
fn parse_json_stdout(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|e| {
        panic!(
            "config check --json must emit one JSON object, valid or not: {e}\nstdout={:?}\nstderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
    })
}

#[test]
fn config_check_reports_a_misspelled_key_and_exits_nonzero() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let cfg = config_toml_path(home.path());
    let original = std::fs::read_to_string(&cfg).unwrap();
    let broken = original.replacen("[defaults]\n", "[defaults]\nbadkey_typo = 1\n", 1);
    assert_ne!(
        broken, original,
        "fixture assumption broken — init no longer writes a bare [defaults] header"
    );
    std::fs::write(&cfg, &broken).unwrap();

    let human = run_tapectl(home.path(), &["config", "check"]);
    assert_eq!(
        human.status.code(),
        Some(2),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert!(
        String::from_utf8_lossy(&human.stdout).contains("badkey_typo"),
        "{}",
        String::from_utf8_lossy(&human.stdout)
    );

    let json_run = run_tapectl(home.path(), &["--json", "config", "check"]);
    assert_eq!(json_run.status.code(), Some(2));
    let parsed = parse_json_stdout(&json_run);
    assert_eq!(parsed["valid"], serde_json::json!(false));
    let problems = parsed["problems"]
        .as_array()
        .expect("problems must be an array");
    assert!(
        problems
            .iter()
            .any(|p| p.as_str().unwrap().contains("badkey_typo")),
        "{parsed}"
    );
}

#[test]
fn config_check_reports_a_bad_closed_set_value_and_exits_nonzero() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let cfg = config_toml_path(home.path());
    let original = std::fs::read_to_string(&cfg).unwrap();
    let broken = original.replace("compression = \"none\"", "compression = \"banana\"");
    assert_ne!(
        broken, original,
        "fixture assumption broken — init no longer writes defaults.compression = \"none\""
    );
    std::fs::write(&cfg, &broken).unwrap();

    let human = run_tapectl(home.path(), &["config", "check"]);
    assert_eq!(human.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&human.stdout).contains("banana"),
        "{}",
        String::from_utf8_lossy(&human.stdout)
    );

    let json_run = run_tapectl(home.path(), &["--json", "config", "check"]);
    assert_eq!(json_run.status.code(), Some(2));
    let parsed = parse_json_stdout(&json_run);
    assert_eq!(parsed["valid"], serde_json::json!(false));
    assert!(
        parsed["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains("banana")),
        "{parsed}"
    );
}

/// Acceptance criterion, verbatim: "A config so malformed it is not valid
/// TOML reports that, once."
#[test]
fn config_check_on_syntactically_invalid_toml_reports_it_exactly_once() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let cfg = config_toml_path(home.path());
    std::fs::write(&cfg, "this is not [ valid toml {{{\n").unwrap();

    let json_run = run_tapectl(home.path(), &["--json", "config", "check"]);
    assert_eq!(json_run.status.code(), Some(2));
    let parsed = parse_json_stdout(&json_run);
    assert_eq!(parsed["valid"], serde_json::json!(false));
    let problems = parsed["problems"].as_array().unwrap();
    assert_eq!(
        problems.len(),
        1,
        "a syntactically broken file must report its one problem once: {parsed}"
    );
}

/// The end-to-end acceptance demo (issue #173, process step 6): an unknown
/// key, a bad closed-set value, and a missing staging directory, all at
/// once, must ALL THREE be reported in a single run, with a non-zero exit
/// and a still-valid `--json` object.
#[test]
fn config_check_reports_all_three_problems_from_one_broken_config_at_once() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let cfg = config_toml_path(home.path());
    let original = std::fs::read_to_string(&cfg).unwrap();

    // (a) unknown key, (b) bad closed-set value.
    let mut broken = original.replacen("[defaults]\n", "[defaults]\nbadkey_typo = 1\n", 1);
    broken = broken.replace("compression = \"none\"", "compression = \"banana\"");
    assert_ne!(broken, original, "fixture assumption broken");
    std::fs::write(&cfg, &broken).unwrap();

    // (c) missing staging directory — remove the one `init` created.
    let staging_dir = home.path().join(".tapectl").join("staging");
    assert!(
        staging_dir.is_dir(),
        "fixture assumption: init creates staging"
    );
    std::fs::remove_dir_all(&staging_dir).unwrap();

    let human = run_tapectl(home.path(), &["config", "check"]);
    assert_eq!(
        human.status.code(),
        Some(2),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    let human_text = String::from_utf8_lossy(&human.stdout);
    assert!(human_text.contains("badkey_typo"), "{human_text}");
    assert!(human_text.contains("banana"), "{human_text}");
    assert!(
        human_text.contains("staging") && human_text.contains("does not exist"),
        "{human_text}"
    );

    let json_run = run_tapectl(home.path(), &["--json", "config", "check"]);
    assert_eq!(json_run.status.code(), Some(2));
    let parsed = parse_json_stdout(&json_run);
    assert_eq!(parsed["valid"], serde_json::json!(false));
    let problems = parsed["problems"].as_array().unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.as_str().unwrap().contains("badkey_typo")),
        "{parsed}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.as_str().unwrap().contains("banana")),
        "{parsed}"
    );
    assert_eq!(
        parsed["staging"]["status"],
        serde_json::json!("missing"),
        "{parsed}"
    );
}

// --- issue #261: an ambiguous [[backends.lto]] section must not brick every
// command --------------------------------------------------------------
//
// `Config::load`'s `validate_backends` refuses two `[[backends.lto]]`
// entries whose `device_tape` values canonicalize to the same path
// (`config::device_matches`, which falls back to `std::fs::canonicalize` on
// both sides) — correctly, for a WRITE path: it is what keeps
// `resolve_lto_backend`'s `.find(...)` (issue #222) from silently picking
// whichever backend happens to be first, which on this VM could be the real
// production drive after a reboot renumbers `/dev` (CLAUDE.md's own
// warning). But before this fix `main.rs` ran that same strict check for
// EVERY command, so the exact same transient collision bricked
// `restore`/`catalog rebuild`/`report`/`audit`/`db backup`/`db fsck
// --repair` too — none of which ever resolve an LTO backend for a write.
//
// `ambiguous_backend_config` builds the collision the portable way (a real
// file plus a symlink to it, canonicalizing together) rather than touching
// `/dev` — the same recipe `cli::backend::add`'s own collision tests use.

/// Append two `[[backends.lto]]` entries to `home`'s freshly-`init`ed
/// config whose `device_tape` values are DIFFERENT strings that
/// canonicalize to the SAME path, and return that path (the target) and its
/// by-id-style alias — exactly the shape `Config::validate_backends`
/// refuses (`backend_problems`, `src/config.rs`).
fn write_ambiguous_backend_config(home: &std::path::Path, dev_dir: &std::path::Path) {
    let real = dev_dir.join("nst0");
    std::fs::File::create(&real).unwrap();
    let by_id = dev_dir.join("scsi-XYZZY-nst");
    std::os::unix::fs::symlink(&real, &by_id).unwrap();

    let cfg = config_toml_path(home);
    let mut content = std::fs::read_to_string(&cfg).unwrap();
    content.push_str(&format!(
        "\n[[backends.lto]]\nname = \"a\"\ndevice_tape = \"{}\"\ndevice_sg = \"/dev/sg0\"\ngeneration = \"LTO-6\"\n",
        real.display()
    ));
    content.push_str(&format!(
        "\n[[backends.lto]]\nname = \"b\"\ndevice_tape = \"{}\"\ndevice_sg = \"/dev/sg1\"\ngeneration = \"LTO-6\"\n",
        by_id.display()
    ));
    std::fs::write(&cfg, &content).unwrap();
}

/// The negative control, and the fix's acceptance test in one: a read-only
/// command must survive the exact collision a write command must still
/// refuse.
///
/// Before the fix this failed at the FIRST assertion — `report summary`
/// (1.9.0's `status`; this test now reads `report capacity`, another
/// report) exited 2 with the same `error: failed to load config: ...: backends.lto[0]
/// ("a") and backends.lto[1] ("b") both resolve to device_tape ... — two
/// backends on the same drive make --device resolution ambiguous` every
/// other command got, because `main.rs` loaded the config strictly before
/// any subcommand ran at all. See the issue for the recorded output.
///
/// `report summary` is `ReportCommands::Summary => report_summary(conn,
/// json_output)` (`src/cli/report.rs`) — it does not even use the `Config`
/// its own `run` signature takes, but `main.rs`'s common dispatch still had
/// to build one to get there at all.
///
/// The write side (`volume init`, no `--device`) must refuse IDENTICALLY
/// both before and after the fix, proving the lenient door
/// (`Config::load_tolerating_backend_ambiguity`) is never reachable from a
/// write path. The absence of `resolve_lto_backend`'s OWN ambiguity message
/// ("pass --device to select one", which fires on a bare *count* > 1, with
/// no collision involved) proves the refusal fires at config-load time,
/// before `resolve_lto_backend` ever runs at all.
#[test]
fn ambiguous_backends_no_longer_brick_a_read_command_but_a_write_still_refuses() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let dev_dir = TempDir::new().unwrap();
    write_ambiguous_backend_config(home.path(), dev_dir.path());

    // Read path: must succeed.
    let read_out = run_tapectl(home.path(), &["report", "capacity"]);
    assert!(
        read_out.status.success(),
        "report capacity must survive an ambiguous [[backends.lto]] section \
         (issue #261) — stdout={}\nstderr={}",
        String::from_utf8_lossy(&read_out.stdout),
        String::from_utf8_lossy(&read_out.stderr),
    );

    // Write path: must still refuse, and refuse at CONFIG LOAD.
    let write_out = run_tapectl(home.path(), &["volume", "init", "TESTVOL"]);
    let write_err = String::from_utf8_lossy(&write_out.stderr);
    assert_eq!(
        write_out.status.code(),
        Some(2),
        "write path must refuse; stderr={write_err}"
    );
    assert!(
        write_err.contains("both resolve to device_tape"),
        "write path must refuse with the load-time collision message; \
         stderr={write_err}"
    );
    assert!(
        !write_err.contains("pass --device to select one"),
        "write path must never reach resolve_lto_backend's own ambiguity \
         message — seeing it would mean the refusal did NOT fire at config \
         load, i.e. this command got past the lenient door; stderr={write_err}"
    );
}

/// The same collision, for the rest of the named set (issue #261). Every
/// one of these exits 0 on a freshly-`init`ed, empty catalog even WITHOUT
/// the ambiguous backend config (none of them need any data to succeed —
/// `audit`/`report needs` on zero units, `catalog stats` on an empty
/// catalog, `db backup`/`db fsck --repair` on a fresh database), so a bare
/// success assertion is not vacuous here: anything other than exit 0 —
/// the config-load refusal this issue is about, but equally a panic or a
/// downstream break the tolerant `Config` might cause — is a genuine
/// regression.
#[test]
fn ambiguous_backends_do_not_surface_as_a_config_load_failure_for_the_rest_of_the_named_set() {
    let home = TempDir::new().unwrap();
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let dev_dir = TempDir::new().unwrap();
    write_ambiguous_backend_config(home.path(), dev_dir.path());

    let backup_dest = dev_dir.path().join("backup.db");
    let backup_arg = backup_dest.to_str().unwrap().to_string();
    for args in [
        vec!["audit".to_string()],
        vec!["catalog".to_string(), "stats".to_string()],
        vec!["report".to_string(), "needs".to_string()],
        // `report pending` until 1.9.0, which had this door (item 207).
        vec![
            "stage".to_string(),
            "list".to_string(),
            "--owing".to_string(),
        ],
        vec!["db".to_string(), "backup".to_string(), backup_arg],
        vec!["db".to_string(), "fsck".to_string(), "--repair".to_string()],
    ] {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_tapectl(home.path(), &arg_refs);
        assert!(
            out.status.success(),
            "{arg_refs:?} must exit 0 on an ambiguous [[backends.lto]] section \
             (issue #261) — stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

// --- issue #228: the startup path's four defects ------------------------
//
// Every test here spawns the real binary, because that is the only place
// `main()`'s pre-subscriber resolution and `run()`'s authoritative one both
// run. They are named with a common `issue_228_` prefix so the whole group
// runs in one `cargo test --test cli_smoke issue_228`.
//
// All five were confirmed RED against the pre-fix binary before the fix
// landed; see the issue for the recorded output.

/// Spawn the binary with a fully-scrubbed environment: an inherited
/// `TAPECTL_HOME` would mask the very rows these tests exercise, and
/// `current_dir` matters because two of the defects resolve the home
/// *relative to the working directory*.
fn spawn_scrubbed(
    cwd: &std::path::Path,
    args: &[&str],
    envs: &[(&str, &std::ffi::OsStr)],
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("HOME")
        .env_remove("TAPECTL_HOME")
        .env_remove("XDG_CONFIG_HOME");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to spawn tapectl binary")
}

/// Finding 1. The notice that says "`--config` relocated your home" must not
/// be suppressible by the config file that caused the relocation.
///
/// `logging.level` filtering every other `warn!` is by design (issue #172).
/// This ONE notice is different: it is about the resolution the file itself
/// caused, and before issue #172's range it was unconditional. So it is
/// emitted outside the tracing pipeline, the way
/// `print_escrow_secret_warning` already is.
#[test]
fn issue_228_a_relocated_config_cannot_silence_its_own_relocation_notice() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");
    let cwd = TempDir::new().expect("tempdir");
    let cfg = archive.path().join("config.toml");

    let init = spawn_scrubbed(
        cwd.path(),
        &["--config", cfg.to_str().unwrap(), "init"],
        &[("HOME", real_home.path().as_os_str())],
    );
    assert!(
        init.status.success(),
        "init --config failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // `init` writes a `[logging]` table with `level = "warn"`; flip it in
    // place (appending a second `[logging]` would be a TOML duplicate-key
    // error, not a config an operator could actually have).
    let written = std::fs::read_to_string(&cfg).expect("read init-written config");
    assert!(
        written.contains("level = \"warn\""),
        "init must write logging.level for this test to mean anything; config was:\n{written}"
    );
    std::fs::write(
        &cfg,
        written.replace("level = \"warn\"", "level = \"error\""),
    )
    .expect("rewrite config");

    let out = spawn_scrubbed(
        cwd.path(),
        &["--config", cfg.to_str().unwrap(), "config", "show"],
        &[("HOME", real_home.path().as_os_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "config show failed: stderr={stderr}\nstdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("--home"),
        "logging.level = \"error\" must not silence the notice that this very config \
         relocated the home; stderr={stderr:?}"
    );
}

/// Finding 2(a). `TAPECTL_HOME=""` is a variable a wrapper forgot to set —
/// `TAPECTL_HOME=$ARCHIVE_ROOT tapectl init` with `ARCHIVE_ROOT` unset. It
/// must fall back to `~/.tapectl`, not invent a whole new archive in
/// whatever directory the process happened to be started in.
#[test]
fn issue_228_empty_tapectl_home_falls_back_instead_of_inventing_an_archive_in_cwd() {
    let real_home = TempDir::new().expect("tempdir");
    let cwd = TempDir::new().expect("tempdir");

    let out = spawn_scrubbed(
        cwd.path(),
        &["init"],
        &[
            ("HOME", real_home.path().as_os_str()),
            ("TAPECTL_HOME", std::ffi::OsStr::new("")),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "init failed: {stderr}");
    assert!(
        !cwd.path().join("tapectl.db").exists(),
        "an empty TAPECTL_HOME created an archive in the working directory; stderr={stderr}"
    );
    assert!(
        real_home.path().join(".tapectl/tapectl.db").exists(),
        "an empty TAPECTL_HOME must be treated as unset and fall back to ~/.tapectl; \
         stderr={stderr}"
    );
}

/// Finding 2(b). The same value passed as `--home` is a hard clap error
/// (`Error::invalid_utf8`). Via the environment it was silently discarded
/// and the REAL `~/.tapectl` used instead — the flag refuses loudly, the
/// env var failed silently into the production catalog.
#[test]
fn issue_228_non_utf8_tapectl_home_is_refused_not_silently_swapped_for_the_real_home() {
    use std::os::unix::ffi::OsStrExt;

    let real_home = TempDir::new().expect("tempdir");
    let cwd = TempDir::new().expect("tempdir");
    let bad = std::ffi::OsStr::from_bytes(b"/nonexistent/tapectl-\xff-archive");

    let out = spawn_scrubbed(
        cwd.path(),
        &["init"],
        &[
            ("HOME", real_home.path().as_os_str()),
            ("TAPECTL_HOME", bad),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a non-UTF-8 TAPECTL_HOME must be refused, not ignored; stderr={stderr}"
    );
    assert!(
        stderr.contains("TAPECTL_HOME"),
        "the refusal must name the variable it is refusing; stderr={stderr:?}"
    );
    assert!(
        !real_home.path().join(".tapectl/tapectl.db").exists(),
        "a non-UTF-8 TAPECTL_HOME silently initialized the REAL home; stderr={stderr}"
    );
}

/// Finding 2, same class, `src/config.rs`. With `HOME` unset — cron,
/// systemd, a container — the default home was `/root/.tapectl`: a guess,
/// and the wrong archive. Refuse and name the variable instead.
#[test]
fn issue_228_unset_home_is_refused_rather_than_guessed_as_root() {
    let cwd = TempDir::new().expect("tempdir");

    let out = spawn_scrubbed(cwd.path(), &["init"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "an unset HOME must be refused, not guessed; stderr={stderr}"
    );
    assert!(
        stderr.contains("HOME"),
        "the refusal must name HOME (and suggest --home/TAPECTL_HOME); stderr={stderr:?}"
    );
}

/// Finding 2, the lazy half. An unset `HOME` must only be fatal when it is
/// actually what the home would be derived from — `--home`/`TAPECTL_HOME`
/// is precisely the cron/systemd invocation the refusal above exists for,
/// and it must keep working.
#[test]
fn issue_228_unset_home_is_fine_when_the_home_is_named_explicitly() {
    let archive = TempDir::new().expect("tempdir");
    let cwd = TempDir::new().expect("tempdir");

    let out = spawn_scrubbed(
        cwd.path(),
        &["--home", archive.path().to_str().unwrap(), "init"],
        &[],
    );
    assert!(
        out.status.success(),
        "--home with HOME unset must work: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(archive.path().join("tapectl.db").exists());

    let env_run = spawn_scrubbed(
        cwd.path(),
        &["--home", archive.path().to_str().unwrap(), "config", "show"],
        &[],
    );
    assert!(
        env_run.status.success(),
        "a second command with HOME unset must work too: {}",
        String::from_utf8_lossy(&env_run.stderr)
    );
}

/// Finding 4. `Path::new("config.toml").parent()` is `Some("")`, not
/// `None`, so the `unwrap_or(".")` guard never fired for the common
/// bare-relative case and the one message whose entire job is to name the
/// home rendered it as nothing at all.
///
/// The assertion is deliberately format-independent: whatever the notice
/// looks like, the text after `home=` must start with a real character.
#[test]
fn issue_228_a_bare_relative_config_names_a_non_empty_home_in_the_notice() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");

    let out = spawn_scrubbed(
        archive.path(),
        &["--config", "config.toml", "init"],
        &[("HOME", real_home.path().as_os_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "init failed: {stderr}");

    let after = stderr
        .split("home=")
        .nth(1)
        .unwrap_or_else(|| panic!("the relocation notice must name a home; stderr={stderr:?}"));
    assert!(
        after.starts_with(|c: char| !c.is_whitespace()),
        "the notice rendered an EMPTY home for a bare-relative --config; stderr={stderr:?}"
    );

    // And the derivation itself is unchanged: the home is still the config
    // file's directory, which for a bare-relative path is the cwd.
    assert!(
        archive.path().join("tapectl.db").exists(),
        "--config must still relocate the home to the config's directory; stderr={stderr}"
    );
}

/// Finding 4's knock-on. An empty home string reached `create_dir_all("")`
/// (a documented no-op) and then `secure_path(Path::new(""), 0o700)`, whose
/// ENOENT surfaced as a second, entirely confusing warning about
/// permissions on a path the operator never named.
#[test]
fn issue_228_a_bare_relative_config_emits_no_spurious_permissions_warning() {
    let real_home = TempDir::new().expect("tempdir");
    let archive = TempDir::new().expect("tempdir");

    let out = spawn_scrubbed(
        archive.path(),
        &["--config", "config.toml", "init"],
        &[("HOME", real_home.path().as_os_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "init failed: {stderr}");
    assert!(
        !stderr.contains("could not set restrictive permissions"),
        "the empty derived home produced a second, confusing warning; stderr={stderr:?}"
    );
}

/// Minimal fixture for issue #244's CLI gate: one unit with exactly one
/// `completed` write on a `sealed` volume, its lone `stage_set` still
/// `'staged'` -- the exact vacuous-pass shape `clean_staging`'s own
/// non-force guard accepts on its own
/// (`default_guard_cleans_when_the_only_planned_copy_completed`,
/// `src/staging/clean.rs`). No `stage_slices`/on-disk `.age` file is
/// needed: the CLI's under-copied gate (`src/cli/staging.rs`) refuses
/// BEFORE `clean_staging` ever runs, so nothing here is read from disk.
/// Modelled on `seed_planned_write_session` above.
fn seed_one_completed_copy_stage_set(home: &std::path::Path, label: &str) {
    let db_path = home.join(".tapectl").join("tapectl.db");
    let conn = tapectl::db::open(&db_path).expect("open db to seed staging-clean fixture");

    conn.execute(
        "INSERT INTO tenants (name, is_operator, status) VALUES (?1, 0, 'active')",
        params![format!("tenant-{label}")],
    )
    .expect("insert tenant");
    let tenant_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO units (uuid, name, tenant_id, current_path, status)
         VALUES (?1, ?2, ?3, '/tmp/unit', 'active')",
        params![format!("uuid-{label}"), format!("unit-{label}"), tenant_id],
    )
    .expect("insert unit");
    let unit_id = conn.last_insert_rowid();

    // 'current': `policy::coverage::CoverageQuery::current_unit` only
    // counts a unit's CURRENT snapshot(s), matching what a real sealed
    // write promotes its snapshot to.
    conn.execute(
        "INSERT INTO snapshots (unit_id, version, status, source_path, file_count, total_size)
         VALUES (?1, 1, 'current', '/tmp/unit', 1, 32)",
        params![unit_id],
    )
    .expect("insert snapshot");
    let snapshot_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
        params![snapshot_id],
    )
    .expect("insert stage_set");
    let stage_set_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
         VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
        params![label],
    )
    .expect("insert volume");
    let volume_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
         VALUES (?1, ?2, ?3, 'completed')",
        params![stage_set_id, snapshot_id, volume_id],
    )
    .expect("insert writes row");
}

/// Issue #244 (ADR-0012's 2026-09-17 amendment), revised by issue #262:
/// `stage clean --json`'s report must itself be a single, parseable JSON
/// document on stdout -- never a JSON object beside a plain-text line
/// (issue #56's defect class, guarded live by
/// `scripts/lifecycle-suite.sh`'s "assert the WHOLE stdout parses"). This is
/// checked against the real binary, not the in-process `cli::staging::run`
/// unit tests in `src/cli/staging.rs`, because only a real process run
/// distinguishes "printed to stdout" from "baked into the error and printed
/// to stderr at exit".
///
/// Before #262, this fixture (one unit, one completed copy, below
/// min_copies=2) made the WHOLE command refuse with `"refused": true`. #262
/// changed that: with nothing else in the database to release, the command
/// now SUCCEEDS (there is genuinely nothing to release, so `sets_cleaned`
/// is 0) and reports the retention via a `"retained"` array instead of an
/// error.
#[test]
fn staging_clean_json_retained_report_is_one_parseable_document() {
    let home = TempDir::new().expect("tempdir");
    let init = run_tapectl_noninteractive(home.path(), &["init"]);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let config_path = home.path().join(".tapectl").join("config.toml");
    let mut cfg = tapectl::config::Config::load(&config_path).expect("load freshly-init'd config");
    cfg.defaults.min_copies = 2;
    cfg.save(&config_path).expect("save edited config");

    seed_one_completed_copy_stage_set(home.path(), "PM244-JSON");

    let out = run_tapectl_noninteractive(home.path(), &["--json", "stage", "clean"]);
    assert!(
        out.status.success(),
        "issue #262: stage clean must succeed (retaining, not refusing) \
         when a unit is below its policy's min_copies: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "stage clean --json's report did not parse as one JSON document: {e}\n\
             stdout={stdout:?}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(
        parsed["sets_cleaned"],
        serde_json::json!(0),
        "nothing else was covered, so nothing should have been released: {parsed}"
    );
    let retained = parsed["retained"]
        .as_array()
        .unwrap_or_else(|| panic!("missing 'retained' array: {parsed}"));
    assert!(
        retained
            .iter()
            .any(|u| u["unit"] == "unit-PM244-JSON" && u["copies"] == 1 && u["copy_floor"] == 2),
        "expected unit-PM244-JSON at 1/2 copies: {retained:?}"
    );
}

/// Negative control for the test above: with `--force`, the same fixture
/// must clean exactly as it always has -- the new gate must not change
/// `--force`'s behaviour, only whether the gate is reached at all.
#[test]
fn staging_clean_force_still_overrides_the_under_copied_refusal() {
    let home = TempDir::new().expect("tempdir");
    let init = run_tapectl_noninteractive(home.path(), &["init"]);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let config_path = home.path().join(".tapectl").join("config.toml");
    let mut cfg = tapectl::config::Config::load(&config_path).expect("load freshly-init'd config");
    cfg.defaults.min_copies = 2;
    cfg.save(&config_path).expect("save edited config");

    seed_one_completed_copy_stage_set(home.path(), "PM244-FORCE");

    let out = run_tapectl_noninteractive(home.path(), &["stage", "clean", "--force"]);
    assert!(
        out.status.success(),
        "stage clean --force must still clean: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("cleaned 1 stage set"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Issue #296 / ADR-0013 §3: `report health --json` after migration 021,
/// pinned by parsing the WHOLE stdout as one JSON document and comparing it
/// to the complete expected value — every key, every row, in order.
///
/// Three readings, one per attribution state: a fully attributed one
/// (volume, contact, drive, cartridge); a drive-only one with NO volume,
/// which the old INNER JOIN to `volumes` silently dropped; and a pre-021
/// one with no contact, whose `drive_serial`/`cartridge_barcode` must be
/// `null` — "not recorded", never a guess.
#[test]
fn report_health_json_carries_drive_and_cartridge_and_keeps_drive_only_readings() {
    let home = TempDir::new().expect("tempdir");
    let init_out = run_tapectl(home.path(), &["init"]);
    assert!(
        init_out.status.success(),
        "init failed: stderr={}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let db_path = home.path().join(".tapectl").join("tapectl.db");
    {
        let conn = tapectl::db::open(&db_path).expect("open the initialized db");
        conn.execute_batch(
            "INSERT INTO volumes (id, label, backend_type, backend_name, media_type, capacity_bytes, status)
                VALUES (1, 'V-FULL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed'),
                       (2, 'V-OLD',  'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
             INSERT INTO cartridges (id, barcode, media_type, nominal_capacity)
                VALUES (10, 'CART01', 'LTO-6', 2500000000000);
             INSERT INTO drives (id, serial) VALUES (20, 'SER-A'), (21, 'SER-B');
             INSERT INTO cartridge_contacts (id, cartridge_id, volume_id, drive_id, operation, device)
                VALUES (30, 10, 1, 20, 'volume write', '/dev/nst0'),
                       (31, NULL, NULL, 21, 'volume identify', '/dev/nst0');
             INSERT INTO health_logs (volume_id, contact_id, logged_at, operation, total_bytes,
                                      total_corrected, total_uncorrected, tape_alerts)
                VALUES (1, 30, '2026-09-22 03:00:00', 'write', 4096, 2, 1, 0),
                       (NULL, 31, '2026-09-22 02:00:00', 'verify', NULL, NULL, 0, NULL),
                       (2, NULL, '2026-09-22 01:00:00', 'write', 1024, 0, 0, NULL);",
        )
        .expect("seed health readings");
    }

    let out = run_tapectl(home.path(), &["report", "health", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "report health --json should exit 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("report health --json stdout did not parse as one JSON document: {e}\n{stdout:?}")
    });
    let rows = parsed["readings"]
        .as_array()
        .expect("an array of readings under `readings`");
    assert_eq!(
        rows.len(),
        3,
        "positive control: every seeded reading is present"
    );

    let readings = serde_json::json!([
        {
            "volume": "V-FULL", "operation": "write", "at": "2026-09-22T03:00:00Z",
            "bytes": 4096, "corrected": 2, "uncorrected": 1, "tape_alerts": 0,
            "corrected_no_delay": null, "ecc_invocations": null,
            "drive_serial": "SER-A", "cartridge_barcode": "CART01"
        },
        {
            "volume": null, "operation": "verify", "at": "2026-09-22T02:00:00Z",
            "bytes": null, "corrected": null, "uncorrected": 0, "tape_alerts": null,
            "corrected_no_delay": null, "ecc_invocations": null,
            "drive_serial": "SER-B", "cartridge_barcode": null
        },
        {
            "volume": "V-OLD", "operation": "write", "at": "2026-09-22T01:00:00Z",
            "bytes": 1024, "corrected": 0, "uncorrected": 0, "tape_alerts": null,
            "corrected_no_delay": null, "ecc_invocations": null,
            "drive_serial": null, "cartridge_barcode": null
        }
    ]);
    // No verify recorded read errors here, so no trend; the factor is the
    // `[health]` default, and the floor the fixed one (ADR-0012 2026-10-07
    // item 7).
    let expected = serde_json::json!({
        "readings": readings,
        "read_error_trends": [],
        "read_error_rise_factor": tapectl::tape::read_errors::DEFAULT_RISE_FACTOR,
        "read_error_rise_floor_per_gib": tapectl::tape::read_errors::RISE_FLOOR_PER_GIB,
        // Issue #303, additive: no TapeAlert was raised here.
        "tape_alerts_raised": [],
        // Issue #439, additive: no write recorded a feed ratio here.
        "feed_ratios": [],
    });
    assert_eq!(parsed, expected, "the whole --json document");
}

/// `tapectl --version` prints the BUILD identity — package version, the
/// commit it was built from and the build day — not the bare package
/// version (ADR-0012, 2026-09-24 amendment, item 1). The binary and this
/// test come from the same build-script run, so the strings must agree
/// exactly; clap exits before `main` touches any home, so no tempdir.
#[test]
fn version_flag_prints_the_build_identity() {
    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--version")
        .output()
        .expect("run tapectl --version");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf-8");
    assert_eq!(
        text,
        format!("tapectl {}\n", tapectl::build_info::VERSION),
        "--version must print build_info::VERSION verbatim"
    );
    assert!(
        text.starts_with(&format!("tapectl {} (", tapectl::build_info::PKG_VERSION)),
        "the build identity leads with the package version: {text:?}"
    );
    assert!(
        text.contains(tapectl::build_info::GIT_DESCRIBE)
            && text.contains(tapectl::build_info::BUILD_DATE),
        "the build identity names the commit and the build day: {text:?}"
    );
}

// --- issue #386: progress and the session log ---------------------------

/// The one session log a command left in `<home>/.tapectl/logs/`.
fn only_session_log(home: &std::path::Path, needle: &str) -> String {
    let logs: Vec<std::path::PathBuf> = std::fs::read_dir(home.join(".tapectl").join("logs"))
        .expect("logs dir")
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(needle))
        .collect();
    assert_eq!(logs.len(), 1, "one session, one log: {logs:?}");
    std::fs::read_to_string(&logs[0]).expect("read session log")
}

/// Issue #386: `stage create --json` prints one document, the same six
/// keys per unit (#542 added `left_out`), while the session log under `<home>/logs/` records every
/// phase with UTC timestamps, and progress (plain lines, stderr not being a
/// terminal) never reaches stdout. A one-second interval makes a line
/// likely; the assertions do not depend on one being printed. ADR-0012 item
/// 212: one shape, an array of one object per unit (one unit named, too),
/// pretty-printed.
#[test]
fn stage_create_json_is_one_array_and_its_session_is_logged() {
    let home = TempDir::new().expect("home tempdir");
    let staging_dir = TempDir::new().expect("staging tempdir");
    let source_dir = TempDir::new().expect("source tempdir");
    std::fs::write(source_dir.path().join("a.txt"), b"progress").unwrap();
    let unit_name = prepare_home_for_staging(home.path(), source_dir.path(), staging_dir.path());

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["--json", "stage", "create", &unit_name])
        .env("HOME", home.path())
        .env("TAPECTL_PROGRESS_INTERVAL", "1")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("spawn stage create");
    assert!(
        out.status.success(),
        "stage create: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is one JSON");
    let v = match v.as_array().map(Vec::as_slice) {
        Some([one]) => one.clone(),
        _ => panic!("one unit named is an array of one: {stdout}"),
    };
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "left_out",
            "num_slices",
            "stage_set_id",
            "stream_bytes",
            "total_encrypted_size",
            "unit"
        ]
    );

    let log = only_session_log(home.path(), "-stage-create-unit1-");
    for want in [
        "session start: stage create unit1",
        "phase start: check",
        "phase end: check",
        "phase start: archive",
        "phase end: recheck",
        "phase end: finalize",
        "session end after",
    ] {
        assert!(log.contains(want), "missing {want:?} in:\n{log}");
    }
    // The module's own lines; a teed tracing event may span lines.
    let own = ["session ", "phase ", "wait ", "progress: "];
    let stamped: Vec<&str> = log
        .lines()
        .filter(|l| own.iter().any(|w| l.contains(w)))
        .collect();
    assert!(stamped.len() >= 8, "{log}");
    for line in stamped {
        let ts = line.split(' ').next().unwrap_or("");
        assert!(
            ts.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(ts).is_ok(),
            "every log line leads with a UTC timestamp: {line}"
        );
    }
}

/// `stage create --json` prints no list when its one unit fails: the exit
/// is non-zero and the refusal is the one document (on stderr, or the JSON
/// error on stdout), as before #368 — not an empty `[]` a script would read
/// as "staged nothing, fine". The failure here is the missing escrow
/// recipient (`init --no-escrow`), which is refused inside the stage,
/// before tar.
#[test]
fn stage_create_json_prints_nothing_when_its_one_unit_fails() {
    let home = TempDir::new().expect("home tempdir");
    let source_dir = TempDir::new().expect("source tempdir");
    std::fs::write(source_dir.path().join("a.txt"), b"x").unwrap();
    for args in [
        vec!["init", "--no-escrow"],
        vec!["tenant", "add", "acme"],
        vec![
            "unit",
            "init",
            source_dir.path().to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            "unit1",
        ],
        vec!["snapshot", "create", "unit1"],
    ] {
        let out = run_tapectl(home.path(), &args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = run_tapectl(home.path(), &["--json", "stage", "create", "unit1"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "the stage must fail: {said}");
    assert!(
        said.contains("no escrow recipient"),
        "positive control: the stage itself refused: {said}"
    );
    assert_one_document_or_none(&out.stdout);
    assert!(
        !String::from_utf8_lossy(&out.stdout)
            .trim_start()
            .starts_with('['),
        "no list on stdout for a failed stage"
    );
}

/// Issue #386: `--quiet` keeps progress off stderr entirely, and the
/// session log is still written. `volume info --json` keeps its exact key
/// set while the human output shows the recorded phase timings.
#[test]
fn quiet_silences_progress_and_volume_info_json_keeps_its_shape() {
    let home = TempDir::new().expect("home tempdir");
    let staging_dir = TempDir::new().expect("staging tempdir");
    let source_dir = TempDir::new().expect("source tempdir");
    std::fs::write(source_dir.path().join("a.txt"), b"quiet").unwrap();
    let unit_name = prepare_home_for_staging(home.path(), source_dir.path(), staging_dir.path());

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["--quiet", "stage", "create", &unit_name])
        .env("HOME", home.path())
        .env("TAPECTL_PROGRESS_INTERVAL", "1")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("spawn stage create");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("progress:"), "--quiet: {stderr}");
    let log = only_session_log(home.path(), "-stage-create-unit1-");
    assert!(log.contains("display Off"), "{log}");
    assert!(log.contains("phase end: finalize"), "{log}");

    let import = run_tapectl(
        home.path(),
        &["volume", "import", "PH-1", "--generation", "LTO-6"],
    );
    assert!(import.status.success());
    let conn = tapectl::db::open(&home.path().join(".tapectl").join("tapectl.db")).unwrap();
    conn.execute(
        "INSERT INTO phase_timings
             (session, operation, volume_id, seq, phase, started_at, duration_ms, bytes, outcome)
         SELECT 'S1', 'volume write', id, 1, 'write', '2026-09-30 12:00:00', 8420000,
                1319413953331, 'ok'
         FROM volumes WHERE label = 'PH-1'",
        [],
    )
    .unwrap();
    drop(conn);

    let human = run_tapectl(home.path(), &["volume", "info", "PH-1"]);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("Phase timings (volume write, session S1):"),
        "{text}"
    );
    assert!(text.contains("2h 20m"), "{text}");
    assert!(text.contains("1.20 TiB"), "{text}");

    let json = run_tapectl(home.path(), &["--json", "volume", "info", "PH-1"]);
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).expect("volume info --json");
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "backend_name",
            "backend_type",
            "bytes_written",
            "capacity_bytes",
            "cartridge_barcode",
            "cartridge_serial",
            "condition",
            "created_at",
            "deposits",
            "ended_after",
            "feed_ratios",
            "first_write",
            "label",
            "largest_units",
            "last_write",
            "location",
            "media_type",
            "notes",
            "range_units",
            "sealed_at",
            "status",
            "tenants",
            "unit_count",
            "unit_total_bytes",
            "units",
            "units_first_seen",
            "units_last_seen",
            "verifications",
            "write_lbp",
            "write_lbp_note",
            "writes",
        ],
        "volume info --json is unchanged by issue #386 (sealed_at was added after it, \
         for first-run.sh step 13; feed_ratios by issue #439; ended_after by \
         issue #490; range_units by #478; write_lbp and write_lbp_note by #388)"
    );
}

// --- issue #404: signals stop a long run cleanly; tar dies with tapectl ---

/// A stand-in for tar whose archive run never finishes on its own: on
/// `--create` (the stream, on standard output) outside the probe's own
/// directory (whose file is `acl-probe`) it records its pid next to itself
/// and becomes `sleep 60` (same pid, so the death signal set before exec
/// still applies); everything else (`--version`, the probe's archive of one
/// file) is the real tar.
fn slow_tar(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("slow-tar");
    stub::executable(&script, "#!/bin/sh\n\
         if [ \"$1\" = --create ] && [ ! -e acl-probe ]; then echo $$ > \"$0.pid.tmp\"; mv \"$0.pid.tmp\" \"$0.pid\"; exec sleep 60; fi\n\
         exec tar \"$@\"\n");
    script
}

/// A home staged up to `stage create`, using [`slow_tar`]; returns the
/// spawned `stage create` child and the fake tar's pid once it is running.
fn stage_create_parked_in_tar(
    home: &std::path::Path,
    staging: &std::path::Path,
    source: &std::path::Path,
    bin_dir: &std::path::Path,
) -> (std::process::Child, u32) {
    let unit = prepare_home_for_staging(home, source, staging);
    assert_eq!(unit, "unit1");
    let script = slow_tar(bin_dir);
    let config_path = home.join(".tapectl").join("config.toml");
    let mut cfg = tapectl::config::Config::load(&config_path).unwrap();
    cfg.tar.binary = script.to_string_lossy().to_string();
    cfg.save(&config_path).unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["stage", "create", "unit1"])
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn stage create");
    let pid_file = bin_dir.join("slow-tar.pid");
    let start = std::time::Instant::now();
    while !pid_file.exists() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "tar never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let tar_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (child, tar_pid)
}

/// Whether `pid` is still a live (not zombie) process.
fn process_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            // `pid (comm) S ...` — the state follows the last ')'.
            let state = stat.rsplit(')').next().unwrap_or("").trim_start();
            !state.starts_with('Z')
        }
        Err(_) => false,
    }
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if start.elapsed() > limit {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Issue #404: SIGINT, SIGTERM and SIGHUP sent to `stage create` while tar
/// runs each stop it within seconds, through the handled path: exit by
/// status (not by the signal), the message naming where it stopped and
/// what to run next, tar reaped, and the stage set `failed` so a re-run
/// starts it over. Before #404 SIGTERM and SIGHUP killed tapectl outright
/// (leaving the archiver running), and SIGINT waited for it to finish.
fn a_signal_stops_stage_create_cleanly(signal: &str) {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    let home = TempDir::new().unwrap();
    let staging = TempDir::new().unwrap();
    let source = TempDir::new().unwrap();
    std::fs::write(source.path().join("a.txt"), b"some content").unwrap();
    let bin = TempDir::new().unwrap();

    let (mut child, tar_pid) =
        stage_create_parked_in_tar(home.path(), staging.path(), source.path(), bin.path());
    let sent = Command::new("kill")
        .args([&format!("-{signal}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());

    let status = wait_with_timeout(&mut child, std::time::Duration::from_secs(20));
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = Command::new("kill")
            .args(["-KILL", &tar_pid.to_string()])
            .status();
        panic!("SIG{signal}: stage create did not stop within 20 s");
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(
        status.signal(),
        None,
        "SIG{signal} must be handled, not kill the process: {status:?}\n{stderr}"
    );
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("stopped by a signal: stage create unit1: tar was stopped while archiving"),
        "SIG{signal}: {stderr}"
    );
    assert!(
        // Review 16 WP-10: the version is named, the one spelling that
        // stages it again whether this was a first stage or a re-stage.
        stderr.contains("run `tapectl stage create unit1 --version 1` to stage it again"),
        "{stderr}"
    );
    assert!(!process_alive(tar_pid), "tar must not outlive the stop");

    // As after any failed stage, the next open's sweep marks the set
    // `failed` (its lock is free), and `stage create` starts it over.
    let swept = run_tapectl(home.path(), &["stage", "list"]);
    assert!(swept.status.success());
    let db = home.path().join(".tapectl").join("tapectl.db");
    let conn = rusqlite::Connection::open(db).unwrap();
    let st: String = conn
        .query_row(
            "SELECT status FROM stage_sets ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        st, "failed",
        "the stopped stage set is swept to failed on the next open"
    );
}

#[test]
fn sigint_stops_stage_create_cleanly() {
    a_signal_stops_stage_create_cleanly("INT");
}

#[test]
fn sigterm_stops_stage_create_cleanly() {
    a_signal_stops_stage_create_cleanly("TERM");
}

#[test]
fn sighup_stops_stage_create_cleanly() {
    a_signal_stops_stage_create_cleanly("HUP");
}

/// Issue #404: `kill -9` of tapectl takes tar with it (`PR_SET_PDEATHSIG`).
/// Before, the archiver kept running, still filling staging.
#[test]
fn tar_dies_with_a_killed_tapectl() {
    let home = TempDir::new().unwrap();
    let staging = TempDir::new().unwrap();
    let source = TempDir::new().unwrap();
    std::fs::write(source.path().join("a.txt"), b"some content").unwrap();
    let bin = TempDir::new().unwrap();

    let (mut child, tar_pid) =
        stage_create_parked_in_tar(home.path(), staging.path(), source.path(), bin.path());
    assert!(process_alive(tar_pid), "positive control: tar is running");
    sigkill(child.id());
    let _ = child.wait();

    let start = std::time::Instant::now();
    while process_alive(tar_pid) {
        if start.elapsed() > std::time::Duration::from_secs(10) {
            let _ = Command::new("kill")
                .args(["-KILL", &tar_pid.to_string()])
                .status();
            panic!("tar (pid {tar_pid}) outlived the tapectl that started it");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Issue #363: `tenant info` printed the escrow key's stored `key_type`
/// (`primary`, the only value migration 001's CHECK leaves it), so the one
/// key that opens every tape read as an ordinary tenant primary. `key list`
/// was fixed in #350; `tenant info` now says `escrow` the same way.
#[test]
fn tenant_info_names_the_escrow_key_as_escrow() {
    let home = TempDir::new().unwrap();
    let init = run_tapectl(home.path(), &["init", "--operator", "op"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let keys = run_tapectl(home.path(), &["key", "list", "--tenant", "op"]);
    let keys = String::from_utf8_lossy(&keys.stdout);
    assert!(
        keys.contains("escrow"),
        "positive control: init registered an escrow key: {keys}"
    );
    let out = run_tapectl(home.path(), &["tenant", "info", "op"]);
    assert!(out.status.success());
    let info = String::from_utf8_lossy(&out.stdout);
    let key_lines: Vec<&str> = info.lines().filter(|l| l.contains(" [")).collect();
    assert!(
        key_lines.iter().any(|l| l.contains("[escrow]")),
        "the escrow key is shown as escrow: {info}"
    );
    assert_eq!(
        key_lines.iter().filter(|l| l.contains("[primary]")).count(),
        1,
        "only the operator's own key reads as primary: {info}"
    );
}

/// Issue #393 and ADR-0012 item 213: `tapectl status` reads the session logs
/// for an account that may not open the catalog — here a home holding only
/// `logs/` and a catalog this account may not read, as an `[ops] group`
/// member sees it. It shows the home and the sessions, says the overview
/// needs the service user, and exits 0: that is the view such an account is
/// meant to have (the 1.9.0 coordinator's OQ9).
#[test]
fn status_reads_the_logs_for_an_account_that_may_not_open_the_catalog() {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: root opens a mode-0 catalog");
        return;
    }
    let home = TempDir::new().unwrap();
    let logs = home.path().join("logs");
    std::fs::create_dir(&logs).unwrap();
    std::fs::write(
        logs.join("20261001T031240Z-volume-write-L6-0001-999999999.log"),
        "2026-10-01T03:12:40.118Z session start: volume write L6-0001 (tapectl 1.1.0, pid 999999999, display Lines)\n\
         2026-10-01T03:12:40.200Z phase start: write (1.20 TiB)\n\
         2026-10-01T05:40:00.000Z phase end: write  2h 27m  1.20 TiB  142.9 MiB/s\n\
         2026-10-01T05:40:01.000Z session result: ok\n\
         2026-10-01T05:40:01.100Z session end after 2h 27m\n",
    )
    .unwrap();
    // The service user's catalog, closed to this account.
    let db = home.path().join("tapectl.db");
    std::fs::write(&db, "").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o000)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(home.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let s = &v["sessions"][0];
    assert_eq!(s["command"], "volume write L6-0001");
    assert_eq!(s["state"], "ended");
    assert_eq!(s["outcome"], "ok");
    assert_eq!(v["logs_dir"], logs.display().to_string());
    assert_eq!(
        v["note"],
        "the overview needs the service user: tapectl-op status"
    );
    assert!(v["units"].is_null(), "{v}");
    assert_eq!(
        std::fs::metadata(&db).unwrap().len(),
        0,
        "status wrote nothing into the catalog"
    );

    let human = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(home.path())
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(0));
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.starts_with(&format!(
            "home: {} (named by --home)\n",
            home.path().display()
        )),
        "{text}"
    );
    assert!(text.contains("running: nothing"), "{text}");
    assert!(text.contains("volume write L6-0001  — ok"), "{text}");
    assert!(
        text.contains("the overview needs the service user: tapectl-op status"),
        "{text}"
    );
}

/// OQ6: a home with session logs and no catalog is not initialized: `status`
/// shows what it can, names the path on stderr, exits 2, and makes nothing.
#[test]
fn status_of_a_home_with_no_catalog_exits_2_naming_it() {
    let home = TempDir::new().unwrap();
    std::fs::create_dir(home.path().join("logs")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(home.path())
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("running: nothing"), "{text}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!(
            "tapectl is not initialized at {}",
            home.path().display()
        )),
        "{err}"
    );
    assert!(
        !home.path().join("tapectl.db").exists(),
        "status created no catalog"
    );

    let json = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .arg("--home")
        .arg(home.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(json.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["exit_code"], 2);
    assert!(
        v["error"].as_str().unwrap().contains("not initialized"),
        "{v}"
    );
    assert_eq!(v["sessions"], serde_json::json!([]));
}

/// A pipe whose reading end is already closed: every write to the returned
/// end fails with EPIPE, as `tapectl … | head` does once `head` has its lines.
fn closed_pipe() -> std::io::PipeWriter {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    writer
}

/// Issue #404's follow-up: a closed stdout pipe must not panic. Before, the
/// first `println!` after the reader went panicked ("failed printing to
/// stdout: Broken pipe") and the process exited 101 — under `first-run.sh`'s
/// `run … | tee`, a write whose tee died to Ctrl-C read as "did not seal".
/// `host check` needs no initialised home and always prints.
#[test]
fn a_closed_stdout_pipe_does_not_panic() {
    let home = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tapectl"))
        .args(["host", "check"])
        .env("HOME", home.path())
        .env_remove("TAPECTL_HOME")
        .stdout(closed_pipe())
        .output()
        .expect("spawn tapectl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked"),
        "a closed stdout must not panic: {stderr}"
    );
    // 0 quiet or 1 findings: `host check`'s own codes, never 101.
    assert!(
        matches!(out.status.code(), Some(0) | Some(1)),
        "exit {:?}, stderr: {stderr}",
        out.status.code()
    );
}

/// ADR-0012 item 220: `tapectl completions zsh | head -3` panicked with exit
/// 101 — `clap_complete` `expect`s its own writes, and they went straight to
/// stdout, around `tapectl::output`. A pipe already closed when the first
/// byte is written is the deterministic form of `head` having gone. The
/// open-pipe run is the positive control: the script is really generated.
#[test]
fn completions_into_a_closed_pipe_exit_0() {
    let home = TempDir::new().unwrap();
    let run = |closed: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
        cmd.args(["completions", "zsh"])
            .env("HOME", home.path())
            .env_remove("TAPECTL_HOME");
        if closed {
            cmd.stdout(closed_pipe());
        }
        cmd.output().expect("spawn tapectl")
    };
    let open = run(false);
    assert_eq!(open.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&open.stdout).starts_with("#compdef tapectl"),
        "positive control: the zsh script is generated"
    );
    let closed = run(true);
    let stderr = String::from_utf8_lossy(&closed.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(closed.status.code(), Some(0), "stderr: {stderr}");
}

/// ADR-0012 item 220: `unit check-integrity` exited 0 whatever it found.
/// Through the binary (main's Unit arm): 0 on a clean source, 1 once a
/// staged file is missing.
#[test]
fn unit_check_integrity_exits_1_when_a_staged_file_is_missing() {
    let home = TempDir::new().unwrap();
    let staging = TempDir::new().unwrap();
    let source = TempDir::new().unwrap();
    std::fs::write(source.path().join("a.txt"), b"alpha").unwrap();
    std::fs::write(source.path().join("b.txt"), b"bravo").unwrap();
    let unit = prepare_home_for_staging(home.path(), source.path(), staging.path());
    let staged = run_tapectl(home.path(), &["stage", "create", &unit]);
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );

    let clean = run_tapectl(home.path(), &["unit", "check-integrity", &unit]);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "positive control, a clean source: {}",
        String::from_utf8_lossy(&clean.stdout)
    );

    std::fs::remove_file(source.path().join("b.txt")).unwrap();
    let out = run_tapectl(home.path(), &["--json", "unit", "check-integrity", &unit]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(
        (v["missing"].clone(), v["ok"].clone()),
        (1.into(), 1.into()),
        "{v}"
    );
}

/// ADR-0012 item 210: `snapshot create` takes several units. Each is walked
/// and reported on its own; one that fails (here a unit that does not
/// exist) stops none of the others, and the command then exits with an
/// error naming it. With `--json`, several units are an array of the units
/// snapshotted; one unit is the object it always was.
#[test]
fn snapshot_create_takes_several_units_and_one_failing_stops_none() {
    let home = TempDir::new().unwrap();
    let h = home.path();
    let ok = |args: &[&str]| {
        let out = run_tapectl(h, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    ok(&["init"]);
    ok(&["tenant", "add", "acme"]);
    let src = TempDir::new().unwrap();
    for u in ["alpha", "gamma"] {
        let d = src.path().join(u);
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f.txt"), u).unwrap();
        ok(&[
            "unit",
            "init",
            d.to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            u,
        ]);
    }

    let out = run_tapectl(h, &["snapshot", "create", "alpha", "nope", "gamma"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("snapshot created: alpha v1"), "{stdout}");
    assert!(
        stdout.contains("snapshot created: gamma v1"),
        "the unit after the failing one still ran: {stdout}"
    );
    assert!(
        stderr.contains("1 unit of 3 failed") && stderr.contains("nope"),
        "{stderr}"
    );
    assert_eq!(out.status.code(), Some(2), "{stderr}");

    // Several units under --json: one array, one object per unit.
    let out = ok(&["--json", "snapshot", "create", "alpha", "gamma"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON value");
    let units: Vec<&str> = v
        .as_array()
        .expect("several units are an array")
        .iter()
        .map(|r| r["unit"].as_str().unwrap())
        .collect();
    assert_eq!(units, ["alpha", "gamma"], "{v}");
    assert_eq!(v[0]["minted"], false, "unchanged since v1: {v}");

    // One unit: the same shape, an array of one (ADR-0012 item 212: each
    // command has one shape).
    let out = ok(&["--json", "snapshot", "create", "alpha"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON value");
    assert_eq!(v.as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(v[0]["unit"], "alpha", "{v}");

    // A failure under --json is ONE document: no array of the successes
    // beside the error. The error is it, and it names what was snapshotted.
    let out = run_tapectl(h, &["--json", "snapshot", "create", "alpha", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    assert_one_document_or_none(&out.stdout);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("1 unit of 2 failed")
            && said.contains("nope")
            && said.contains("snapshotted:")
            && said.contains("alpha")
            && said.contains("is unchanged since v1"),
        "{said}"
    );
    assert!(
        !said.contains("reported above"),
        "nothing is above under --json: {said}"
    );

    // A unit named twice is refused before any walk.
    let out = run_tapectl(h, &["snapshot", "create", "alpha", "alpha"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("named twice"));
}

/// ADR-0012 item 225: `snapshot create --all-pending` snapshots every unit
/// that is Pending (CONTEXT.md: never archived, or dirty) and no other, in
/// name order, then a total. With nothing pending it says so and exits 0, and
/// it cannot be given with unit names.
#[test]
fn snapshot_create_all_pending_takes_never_archived_and_dirty_units_only() {
    let home = TempDir::new().unwrap();
    let h = home.path();
    let ok = |args: &[&str]| {
        let out = run_tapectl(h, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    let versions = |unit: &str| -> usize {
        let out = ok(&["--json", "snapshot", "list", "--unit", unit]);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array().unwrap().len()
    };
    ok(&["init"]);
    ok(&["tenant", "add", "acme"]);
    let src = TempDir::new().unwrap();
    for u in ["clean", "dirty", "fresh"] {
        let d = src.path().join(u);
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f.txt"), u).unwrap();
        ok(&[
            "unit",
            "init",
            d.to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            u,
        ]);
    }
    ok(&["snapshot", "create", "clean", "dirty"]);
    // A file added after the snapshot: `dirty`'s source no longer matches it.
    std::fs::write(src.path().join("dirty").join("g.txt"), b"new").unwrap();

    let out = ok(&["snapshot", "create", "--all-pending"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Each line as the named form prints it (sizes count the unit's own
    // dotfile, so only the head is pinned), in name order, then the total.
    let lines: Vec<&str> = stdout.lines().collect();
    // `clean` was snapshotted by the named form above and never staged: it is
    // pending (#529) but needs `stage create`, not a snapshot, so the run
    // names it after the total instead of snapshotting it.
    assert_eq!(lines.len(), 4, "{stdout}");
    assert!(
        lines[0].starts_with("snapshot created: dirty v2 (")
            && lines[1].starts_with("snapshot created: fresh v1 ("),
        "{stdout}"
    );
    assert_eq!(
        lines[2], "total: 2 pending units (1 never archived, 1 dirty)",
        "{stdout}"
    );
    assert_eq!(
        lines[3], "1 unit has a snapshot never staged: tapectl stage create clean",
        "{stdout}"
    );
    assert_eq!(
        (versions("clean"), versions("dirty"), versions("fresh")),
        (1, 2, 1),
        "the clean unit got no version"
    );

    // Every unit now holds a snapshot nothing has staged: pending (#529), so
    // "nothing pending" would be false. Nothing to snapshot, and the stage
    // that is owed is named; exit 0.
    let out = ok(&["snapshot", "create", "--all-pending"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "nothing to snapshot: 3 units have a snapshot never staged: \
         tapectl stage create clean dirty fresh"
    );
    // The same units once their versions are written (the catalog says so
    // directly; staging and a tape are not this test's subject).
    rusqlite::Connection::open(h.join(".tapectl").join("tapectl.db"))
        .unwrap()
        .execute("UPDATE snapshots SET status = 'current'", [])
        .unwrap();

    // Nothing pending now: said, and exit 0; under --json an empty array.
    let out = ok(&["snapshot", "create", "--all-pending"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("nothing pending"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let out = ok(&["--json", "snapshot", "create", "--all-pending"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON value");
    assert_eq!(v, serde_json::json!([]), "{v}");

    // --json with something pending: the named form's array, one object per
    // unit snapshotted, and nothing else on stdout.
    std::fs::write(src.path().join("clean").join("g.txt"), b"new").unwrap();
    let out = ok(&["--json", "snapshot", "create", "--all-pending"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON value");
    let units: Vec<&str> = v
        .as_array()
        .expect("an array")
        .iter()
        .map(|r| r["unit"].as_str().unwrap())
        .collect();
    assert_eq!(units, ["clean"], "{v}");
    assert_eq!(v[0]["minted"], true, "{v}");

    // With a unit named it is refused by clap, before any walk.
    let out = run_tapectl(h, &["snapshot", "create", "--all-pending", "fresh"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Neither names nor the flag: still a usage error.
    let out = run_tapectl(h, &["snapshot", "create"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(versions("fresh"), 1);
}

/// ADR-0012 item 212: a command under `--json` prints at most one document
/// on stdout. A failure is the error alone: nothing on stdout from the
/// command itself, and under the JSON-error envelope one `{"error", …}`
/// object (`from_slice` refuses trailing data, so a second document fails).
fn assert_one_document_or_none(stdout: &[u8]) {
    if String::from_utf8_lossy(stdout).trim().is_empty() {
        return;
    }
    let v: serde_json::Value = serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}): {}",
            String::from_utf8_lossy(stdout)
        )
    });
    assert!(
        v.get("error").is_some(),
        "a failure's one document is the error: {v}"
    );
}

/// ADR-0012 item 210 (OQ21): `key list` without `--tenant` lists every
/// tenant's keys, with a Tenant column; JSON rows carry `tenant`, with
/// `--tenant` too (one shape).
#[test]
fn key_list_without_a_tenant_lists_every_tenants_keys() {
    let home = TempDir::new().unwrap();
    let h = home.path();
    let ok = |args: &[&str]| {
        let out = run_tapectl(h, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    ok(&["init", "--operator", "op"]);
    ok(&["tenant", "add", "acme"]);
    ok(&["tenant", "add", "bravo"]);

    let text = ok(&["key", "list"]);
    let header = text.lines().next().unwrap_or_default();
    assert!(
        header.trim_start().starts_with("Tenant") && header.contains("Alias"),
        "{text}"
    );
    for (tenant, alias) in [
        ("acme", "acme-primary"),
        ("bravo", "bravo-primary"),
        ("op", "op-primary"),
    ] {
        assert!(
            text.lines()
                .any(|l| l.starts_with(tenant) && l.contains(alias)),
            "{tenant}'s {alias} on its own row: {text}"
        );
    }

    let json: serde_json::Value = serde_json::from_str(&ok(&["--json", "key", "list"])).unwrap();
    let pairs: Vec<(String, String)> = json
        .as_array()
        .expect("an array of keys")
        .iter()
        .map(|r| {
            (
                r["tenant"]
                    .as_str()
                    .expect("every row names its tenant")
                    .to_owned(),
                r["alias"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for (tenant, alias) in [("acme", "acme-primary"), ("bravo", "bravo-primary")] {
        assert!(
            pairs.contains(&(tenant.to_owned(), alias.to_owned())),
            "{pairs:?}"
        );
    }

    let one: serde_json::Value =
        serde_json::from_str(&ok(&["--json", "key", "list", "--tenant", "acme"])).unwrap();
    let rows = one.as_array().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r["tenant"] == "acme"), "{one}");
}

/// The stderr twin: an error reported to a closed stderr still exits with
/// the error's own code (the one it gives with stderr open), not a panic's
/// 101.
#[test]
fn a_closed_stderr_pipe_does_not_panic() {
    let home = TempDir::new().unwrap();
    let run = |closed: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tapectl"));
        cmd.args(["unit", "list"])
            .env("HOME", home.path())
            .env_remove("TAPECTL_HOME");
        if closed {
            cmd.stderr(closed_pipe());
        }
        cmd.output().expect("spawn tapectl").status.code()
    };
    let open = run(false);
    assert!(
        matches!(open, Some(c) if c != 0 && c != 101),
        "positive control: an uninitialised home is refused with an error code, got {open:?}"
    );
    assert_eq!(
        run(true),
        open,
        "the not-initialized refusal must exit with its own code with stderr closed"
    );
}

/// Issue #453 (ADR-0012 2026-10-15 later, item 66; 2026-10-16 item 75):
/// `audit`'s `verify_age` fires at the `[defaults] verify_interval_days`
/// value for a unit with no archive set, and at 365 days when the key is
/// absent from the file (the control: the finding is the code default's
/// doing, and an explicit value moves it).
#[test]
fn audit_warns_verify_age_at_the_defaults_interval_with_no_archive_set() {
    let home = TempDir::new().expect("tempdir");
    let init = run_tapectl_noninteractive(home.path(), &["init"]);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    seed_one_completed_copy_stage_set(home.path(), "PM453");

    let verify_age = |home: &std::path::Path| -> Vec<serde_json::Value> {
        let out = run_tapectl_noninteractive(home, &["--json", "audit"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "audit --json is not one document: {e}\nstdout={stdout:?}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        parsed["findings"]
            .as_array()
            .unwrap_or_else(|| panic!("no findings array: {parsed}"))
            .iter()
            .filter(|f| f["check"] == "verify_age")
            .cloned()
            .collect()
    };

    // `init` writes the interval it uses; take the line out so the file is
    // silent about it and only the code default is left to speak.
    let config_file = home.path().join(".tapectl").join("config.toml");
    let written = std::fs::read_to_string(&config_file).expect("read config.toml");
    assert!(written.contains("verify_interval_days = 365"), "{written}");
    let silent: String = written
        .lines()
        .filter(|l| !l.trim_start().starts_with("verify_interval_days"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&config_file, silent).expect("write config.toml");
    let found = verify_age(home.path());
    assert_eq!(
        found.len(),
        1,
        "no archive set and no [defaults] interval: the code default of 365 days applies: {found:?}"
    );
    assert!(
        found[0]["message"]
            .as_str()
            .unwrap()
            .contains("not verified within 365 days"),
        "{found:?}"
    );

    let set = run_tapectl_noninteractive(
        home.path(),
        &["config", "set", "defaults.verify_interval_days", "30"],
    );
    assert!(
        set.status.success(),
        "config set failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    let found = verify_age(home.path());
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["unit"], "unit-PM453");
    assert_eq!(found[0]["severity"], "warning");
    assert!(
        found[0]["message"]
            .as_str()
            .unwrap()
            .contains("not verified within 30 days"),
        "{found:?}"
    );
}

/// ADR-0012 item 212, 1.9.0 Wave 6 (6C): the source and report tables are
/// render-kit tables (borderless, one header case, times in UTC), the JSON
/// keys W3-C left are renamed (OQ5), and an unknown `--volume` or `--unit`
/// is an error (exit 2), never an empty report.
#[test]
fn source_and_report_tables_and_json_keys_after_the_output_sweep() {
    let home = TempDir::new().unwrap();
    let h = home.path();
    let ok = |args: &[&str]| {
        let out = run_tapectl(h, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let json = |args: &[&str]| -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&ok(&all)).unwrap_or_else(|e| panic!("{args:?}: one JSON ({e})"))
    };
    let words = |line: &str| {
        line.split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let borderless = |t: &str| !t.contains('|') && !t.contains('+') && !t.contains("--");
    ok(&["init"]);
    ok(&["tenant", "add", "acme"]);
    let src = TempDir::new().unwrap();
    for u in ["alpha", "beta"] {
        let d = src.path().join(u);
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f.txt"), u).unwrap();
        ok(&[
            "unit",
            "init",
            d.to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            u,
        ]);
    }
    ok(&["snapshot", "create", "alpha"]);

    // unit list: the render kit's table.
    let t = ok(&["unit", "list"]);
    assert_eq!(
        words(t.lines().next().unwrap()),
        ["Name", "Status", "Tenant", "Path", "Tags"],
        "{t}"
    );
    assert!(borderless(&t), "{t}");
    // unit list --json: the tenant by name (OQ5), times RFC 3339.
    let units = json(&["unit", "list"]);
    assert_eq!(units[0]["tenant"], "acme", "{units}");
    assert!(units[0].get("tenant_id").is_none(), "{units}");
    assert!(
        units[0]["created_at"].as_str().unwrap().ends_with('Z'),
        "{units}"
    );

    // snapshot list: the table, its time in UTC; the JSON's in RFC 3339.
    let t = ok(&["snapshot", "list"]);
    assert_eq!(
        words(t.lines().next().unwrap()),
        ["Id", "Unit", "Version", "Status", "Files", "Size", "Created"],
        "{t}"
    );
    assert!(t.lines().nth(1).unwrap().ends_with(" UTC"), "{t}");
    assert!(t.contains("v1") && borderless(&t), "{t}");
    let snaps = json(&["snapshot", "list"]);
    assert!(
        snaps[0]["created_at"].as_str().unwrap().ends_with('Z'),
        "{snaps}"
    );

    // report age lists current versions; a snapshot is not current until a
    // copy is written, so it says so (its table is pinned in report.rs's
    // `capacity_and_age_are_borderless_tables`).
    let t = ok(&["report", "age"]);
    assert!(t.contains("no current snapshots"), "{t}");

    // report dirty --json: a never-archived unit says so (beta has no
    // snapshot), never "new".
    let dirty = json(&["report", "dirty"]);
    let beta = dirty
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["unit"] == "beta")
        .unwrap_or_else(|| panic!("{dirty}"));
    assert_eq!(beta["state"], "never_archived", "{dirty}");

    // report needs --json: the copy floor's one name.
    let needs = json(&["report", "needs", "--all"]);
    let row = &needs["units"][0];
    assert!(row.get("copy_floor").is_some(), "{needs}");
    assert!(row.get("floor").is_none(), "{needs}");

    // report reclaimable --json: the count named for the command.
    let rec = json(&["report", "reclaimable"]);
    assert_eq!(rec["reclaimable"], 0, "{rec}");
    assert!(rec.get("supersedable").is_none(), "{rec}");

    // An unknown --volume or --unit: exit 2, naming it; never a report.
    for args in [
        &["report", "verify-status", "--volume", "nope"][..],
        &["report", "health", "--volume", "nope"],
        &["snapshot", "list", "--unit", "nope"],
        &["report", "age", "--unit", "nope"],
    ] {
        for as_json in [false, true] {
            let mut all: Vec<&str> = if as_json { vec!["--json"] } else { vec![] };
            all.extend_from_slice(args);
            let out = run_tapectl(h, &all);
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.status.code(), Some(2), "{all:?}: {said}");
            assert!(said.contains("nope"), "{all:?}: {said}");
            if as_json {
                assert_one_document_or_none(&out.stdout);
            } else {
                assert!(
                    String::from_utf8_lossy(&out.stdout).trim().is_empty(),
                    "{all:?}: no report printed: {said}"
                );
            }
        }
    }
}

// ── `db import` over a catalog that will not open (issue #530) ──────────────

fn live_catalog(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".tapectl").join("tapectl.db")
}

/// The tenant names in the catalog at `db`, read without migrating it.
fn tenant_names(db: &std::path::Path) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap_or_else(|e| panic!("open {}: {e}", db.display()));
    let mut stmt = conn
        .prepare("SELECT name FROM tenants ORDER BY id")
        .unwrap();
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    names
}

/// A home whose backup holds tenant `in-backup`, and whose live catalog
/// holds `after-backup` too, added after the backup: the row that tells
/// the two apart. Returns the home and the backup file.
fn home_with_a_backup() -> (TempDir, std::path::PathBuf) {
    let home = TempDir::new().expect("tempdir");
    for args in [&["init"][..], &["tenant", "add", "in-backup"][..]] {
        let out = run_tapectl(home.path(), args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let backup = home.path().join("tapectl-backup.db");
    for args in [
        &["db", "backup", backup.to_str().unwrap()][..],
        &["tenant", "add", "after-backup"][..],
    ] {
        let out = run_tapectl(home.path(), args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    (home, backup)
}

/// Make `db` fail SQLite's integrity check while it still opens: two
/// indexes are given each other's b-tree, so each holds entries its table
/// does not have. Every connection is closed again, so nothing is left in a
/// `-wal`.
fn break_integrity(db: &std::path::Path) {
    {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE zz_a (x); CREATE INDEX zz_ai ON zz_a (x);
             INSERT INTO zz_a VALUES (1), (2), (3);
             CREATE TABLE zz_b (y); CREATE INDEX zz_bi ON zz_b (y);
             INSERT INTO zz_b VALUES ('p'), ('q');",
        )
        .unwrap();
        let root = |name: &str| -> i64 {
            conn.query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
        };
        let (a, b) = (root("zz_ai"), root("zz_bi"));
        conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
        conn.execute(
            "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_ai'",
            [b],
        )
        .unwrap();
        conn.execute(
            "UPDATE sqlite_master SET rootpage = ?1 WHERE name = 'zz_bi'",
            [a],
        )
        .unwrap();
        conn.execute_batch("PRAGMA writable_schema = OFF").unwrap();
    }
    let conn = rusqlite::Connection::open(db).unwrap();
    let first: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_ne!(first, "ok", "the fixture must fail the integrity check");
}

/// The path `db import` said it kept the replaced catalog at.
fn kept_path_from(stdout: &str) -> Option<std::path::PathBuf> {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("the catalog it replaced is kept at "))
        .map(std::path::PathBuf::from)
}

/// Issue #530: `db import` runs whatever state the live catalog is in —
/// missing (the gate called the home "not initialized"), empty, not a
/// database, failing its integrity check (`db::open` refused both) — puts
/// the backup in its place, and keeps what it replaced, byte for byte,
/// under the dated name it prints. On the parent the first state stopped at
/// "not initialized" and the other three at "failed to open database".
#[test]
fn db_import_runs_whatever_state_the_live_catalog_is_in_and_keeps_it() {
    for state in [
        "missing",
        "empty",
        "not a database",
        "fails its integrity check",
    ] {
        let (home, backup) = home_with_a_backup();
        let live = live_catalog(home.path());
        match state {
            "missing" => {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{}{suffix}", live.display()));
                }
            }
            "empty" => std::fs::write(&live, b"").unwrap(),
            "not a database" => {
                std::fs::write(&live, b"this was a catalog once\n".repeat(400)).unwrap()
            }
            _ => break_integrity(&live),
        }
        let before = std::fs::read(&live).ok();

        let out = run_tapectl(
            home.path(),
            &["db", "import", backup.to_str().unwrap(), "--yes"],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{state}: db import must run: stdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let names = tenant_names(&live);
        assert!(
            names.contains(&"in-backup".to_string()),
            "{state}: {names:?}"
        );
        assert!(
            !names.contains(&"after-backup".to_string()),
            "{state}: {names:?}"
        );

        match before {
            None => {
                assert_eq!(
                    kept_path_from(&stdout),
                    None,
                    "{state}: nothing to keep: {stdout}"
                );
                let replaced: Vec<_> = std::fs::read_dir(home.path().join(".tapectl"))
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().contains("-replaced-"))
                    .collect();
                assert!(replaced.is_empty(), "{state}: {replaced:?}");
            }
            Some(bytes) => {
                let kept = kept_path_from(&stdout)
                    .unwrap_or_else(|| panic!("{state}: the output names no kept file: {stdout}"));
                assert_eq!(
                    kept.parent(),
                    live.parent(),
                    "{state}: kept beside the catalog"
                );
                assert!(
                    kept.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("tapectl-replaced-"),
                    "{state}: {}",
                    kept.display()
                );
                assert_eq!(
                    std::fs::read(&kept).unwrap(),
                    bytes,
                    "{state}: the kept file is the catalog it replaced, byte for byte"
                );
            }
        }

        for suffix in ["-wal", "-shm"] {
            let sidecar = std::path::PathBuf::from(format!("{}{suffix}", backup.display()));
            assert!(!sidecar.exists(), "{state}: {} was left", sidecar.display());
        }

        // The catalog put back is an ordinary one.
        let fsck = run_tapectl(home.path(), &["db", "fsck"]);
        assert!(
            fsck.status.success(),
            "{state}: db fsck after the import: {}",
            String::from_utf8_lossy(&fsck.stdout)
        );
    }
}

/// Issue #530: what is replaced is kept WHOLE, including the commits still
/// in its `-wal`, and the old `-wal` is never left beside the new catalog
/// (SQLite would replay it into the file it was not written for).
#[test]
fn db_import_keeps_the_commits_still_in_the_replaced_catalogs_wal() {
    let (home, backup) = home_with_a_backup();
    let live = live_catalog(home.path());
    // A connection that never checkpoints, held open across the import, so
    // its commit is in `tapectl.db-wal` and nowhere else.
    let writer = rusqlite::Connection::open(&live).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    writer
        .execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('only-in-wal', 0, 'active')",
            [],
        )
        .unwrap();
    let wal = std::path::PathBuf::from(format!("{}-wal", live.display()));
    assert!(
        std::fs::metadata(&wal)
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        "the fixture's commit must be in the -wal"
    );

    let out = run_tapectl(
        home.path(),
        &["db", "import", backup.to_str().unwrap(), "--yes"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let kept = kept_path_from(&stdout).expect("the output names the kept file");
    std::mem::forget(writer); // never checkpoint into the replaced file

    let kept_names = tenant_names(&kept);
    assert!(
        kept_names.contains(&"only-in-wal".to_string())
            && kept_names.contains(&"after-backup".to_string()),
        "the kept catalog is the replaced one with its -wal: {kept_names:?}"
    );
    let names = tenant_names(&live);
    assert!(
        !names.contains(&"only-in-wal".to_string()) && names.contains(&"in-backup".to_string()),
        "the old -wal was replayed into the imported catalog: {names:?}"
    );
    let conn = rusqlite::Connection::open(&live).unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

/// Issue #530: the source is checked before anything is replaced. A
/// catalog of a newer schema than this tapectl's, one that fails SQLite's
/// integrity check, and a database that is not a catalog of tapectl's are each
/// refused by name, with and without `--dry-run`, and the live catalog is
/// left as it was with no copy made. On the parent all three were imported.
#[test]
fn db_import_refuses_a_newer_a_damaged_or_a_foreign_source() {
    let (home, backup) = home_with_a_backup();
    let live = live_catalog(home.path());

    let newer = home.path().join("newer.db");
    std::fs::copy(&backup, &newer).unwrap();
    {
        let conn = rusqlite::Connection::open(&newer).unwrap();
        conn.pragma_update(None, "user_version", 9999).unwrap();
    }
    let damaged = home.path().join("damaged.db");
    std::fs::copy(&backup, &damaged).unwrap();
    break_integrity(&damaged);
    let foreign = home.path().join("foreign.db");
    {
        let conn = rusqlite::Connection::open(&foreign).unwrap();
        conn.execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('hi');")
            .unwrap();
    }

    for (source, needle) in [
        (
            &newer,
            "is a catalog of schema version 9999, newer than this tapectl's",
        ),
        (&damaged, "fails SQLite's integrity check"),
        (&foreign, "is not a catalog of tapectl's"),
    ] {
        for dry in [false, true] {
            let mut args = vec!["db", "import", source.to_str().unwrap(), "--yes"];
            if dry {
                args.push("--dry-run");
            }
            let out = run_tapectl(home.path(), &args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success(),
                "{args:?} must be refused: stdout={}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(stderr.contains(needle), "{args:?}: {stderr}");
            assert!(
                stderr.contains("nothing was replaced"),
                "{args:?}: {stderr}"
            );
            assert!(
                tenant_names(&live).contains(&"after-backup".to_string()),
                "{args:?} replaced the live catalog"
            );
        }
    }
    let replaced: Vec<_> = std::fs::read_dir(home.path().join(".tapectl"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("-replaced-"))
        .collect();
    assert!(
        replaced.is_empty(),
        "a refused import keeps nothing: {replaced:?}"
    );
    // The check reads each source read only and leaves nothing beside it:
    // `newer.db` is a copy of a WAL-mode backup, which a read-only open
    // gives a `-wal` and a `-shm` it cannot remove itself.
    for source in [&newer, &damaged, &foreign, &backup] {
        for suffix in ["-wal", "-shm"] {
            let sidecar = std::path::PathBuf::from(format!("{}{suffix}", source.display()));
            assert!(!sidecar.exists(), "{} was left", sidecar.display());
        }
    }
}

// ── `init` over a config.toml with no catalog (issue #538) ─────────────────

/// A `config.toml` with a drive in it, made by a real `init` and `drive add`
/// in a throwaway home: what an operator restores into a home before `init`
/// in a recovery.
fn a_config_with_a_drive() -> Vec<u8> {
    let donor = TempDir::new().expect("tempdir");
    for args in [
        &["init", "--no-escrow"][..],
        &[
            "drive",
            "add",
            "--name",
            "kept-drive",
            "--device-tape",
            "/dev/nonexistent-kept-nst",
            "--generation",
            "LTO-6",
        ][..],
    ] {
        let out = run_tapectl(donor.path(), args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::read(donor.path().join(".tapectl").join("config.toml")).unwrap()
}

/// Issue #538: `init` in a home that has a `config.toml` and no catalog
/// keeps the file as it is (its drive survives), says so, and its dry run
/// says it would. On the parent `init` wrote the defaults over it.
#[test]
fn init_keeps_a_config_toml_it_finds_and_says_so() {
    let config = a_config_with_a_drive();
    let home = TempDir::new().expect("tempdir");
    let dir = home.path().join(".tapectl");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), &config).unwrap();

    let out = run_tapectl(home.path(), &["init", "--no-escrow"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&std::fs::read(dir.join("config.toml")).unwrap()),
        String::from_utf8_lossy(&config),
        "init replaced the config.toml it found"
    );
    let show = run_tapectl(home.path(), &["config", "show"]);
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("kept-drive"),
        "the drive survives"
    );
    assert!(
        stdout.contains("(kept: the file that was there, not replaced)"),
        "{stdout}"
    );
}

/// Issue #538: `init --dry-run` over such a home says the file would be
/// kept, and makes nothing.
#[test]
fn init_dry_run_says_it_would_keep_a_config_toml_it_finds() {
    let config = a_config_with_a_drive();
    let home = TempDir::new().expect("tempdir");
    let dir = home.path().join(".tapectl");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), &config).unwrap();

    let dry = run_tapectl(home.path(), &["--dry-run", "init", "--no-escrow"]);
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry.status.success(), "{dry_out}");
    assert!(
        dry_out.contains("(would be kept: the file there is not replaced)"),
        "{dry_out}"
    );
    assert!(!dir.join("tapectl.db").exists(), "a dry run makes nothing");
    assert_eq!(std::fs::read(dir.join("config.toml")).unwrap(), config);
}

/// Issue #538: a `config.toml` that does not load is refused by name, dry
/// run included, before anything is made, and is left as it is.
#[test]
fn init_refuses_a_config_toml_it_finds_that_does_not_load() {
    let home = TempDir::new().expect("tempdir");
    let dir = home.path().join(".tapectl");
    std::fs::create_dir_all(&dir).unwrap();
    let bad = b"[defaults]\nno_such_key = 1\n";
    std::fs::write(dir.join("config.toml"), bad).unwrap();

    for args in [&["--dry-run", "init"][..], &["init"][..]] {
        let out = run_tapectl(home.path(), args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} must refuse");
        assert!(
            stderr.contains("config.toml is there already and does not load"),
            "{args:?}: {stderr}"
        );
        assert!(!dir.join("tapectl.db").exists(), "{args:?} made a catalog");
        assert_eq!(std::fs::read(dir.join("config.toml")).unwrap(), bad);
    }
}

/// ADR-0012 item 365 (Q14, review 15 B9-1): `db backup DIR --keep N`
/// writes its dated copy and then keeps the newest N dated copies in DIR,
/// naming what it removed; `--keep` with a file PATH is refused before
/// anything is written, since only a directory holds dated copies.
#[test]
fn db_backup_keep_prunes_the_directory_and_refuses_a_file() {
    let home = TempDir::new().expect("tempdir");
    let out = run_tapectl(home.path(), &["init"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = home.path().join("backups");
    std::fs::create_dir(&dir).unwrap();
    for st in ["20200101T000000Z", "20200102T000000Z", "20200103T000000Z"] {
        std::fs::write(dir.join(format!("tapectl-{st}.db")), b"old").unwrap();
    }
    let out = run_tapectl(
        home.path(),
        &["db", "backup", dir.to_str().unwrap(), "--keep", "2"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left.len(), 2, "{left:?}");
    assert_eq!(left[0], "tapectl-20200103T000000Z.db", "{left:?}");
    assert!(
        stdout.contains("--keep 2: removed 2 older backups (tapectl-20200102T000000Z.db, tapectl-20200101T000000Z.db)"),
        "{stdout}"
    );

    let file = home.path().join("one.db");
    let out = run_tapectl(
        home.path(),
        &["db", "backup", file.to_str().unwrap(), "--keep", "2"],
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("db backup refuses: --keep needs a directory"),
        "{stderr}"
    );
    assert!(!file.exists(), "nothing was written");

    // `--keep 0` is a usage error: the copy just written is always kept.
    let out = run_tapectl(
        home.path(),
        &["db", "backup", dir.to_str().unwrap(), "--keep", "0"],
    );
    assert_eq!(out.status.code(), Some(2));
}

/// r24-delta cartridge-cli-5 (item 365 Q14): `db backup --keep` says what it
/// wrote before it prunes, so a removal that fails reports after the
/// backup's own report (text or `--json`), not in its place; the exit is 2.
#[test]
fn db_backup_keep_reports_the_backup_before_a_prune_that_fails() {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: root removes a directory whatever its mode");
        return;
    }
    let home = TempDir::new().expect("tempdir");
    let out = run_tapectl(home.path(), &["init"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for json in [false, true] {
        let dir = home.path().join(format!("backups-{json}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("tapectl-20200101T000000Z.db"), b"old").unwrap();
        // Its `.keys` directory holds a directory that cannot be emptied.
        let stuck = dir.join("tapectl-20200101T000000Z.keys/sub");
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("k"), b"secret").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut args = vec!["db", "backup", dir.to_str().unwrap(), "--keep", "1"];
        if json {
            args.insert(0, "--json");
        }
        let out = run_tapectl(home.path(), &args);
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{stdout}{stderr}");
        assert!(stderr.contains("could not remove"), "{stderr}");
        if json {
            let doc: serde_json::Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|e| panic!("one JSON document: {e}: {stdout}"));
            assert_eq!(doc["check"], "ok", "{doc}");
            assert!(
                doc["backup"]
                    .as_str()
                    .is_some_and(|b| b.contains("tapectl-")),
                "{doc}"
            );
        } else {
            assert!(stdout.contains("database backed up to"), "{stdout}");
            // r25-delta cli-db-1: the copy removed before the failure is
            // named (its .db went; its .keys directory could not).
            assert!(
                stdout.contains("--keep 1: removed 1 older backup (tapectl-20200101T000000Z.db)"),
                "{stdout}{stderr}"
            );
            assert!(!dir.join("tapectl-20200101T000000Z.db").exists());
        }
    }
}

/// A complete copy is a backup whether or not the catalog could record it:
/// the result is printed, the exit is 0 (a caller, the timer's wrapper among
/// them, keeps the file) and stderr says what the backup-age check will not
/// know. A trigger stands in for whatever stops the event.
#[test]
fn a_backup_whose_event_cannot_be_written_is_still_a_backup() {
    let home = TempDir::new().expect("tempdir");
    assert!(run_tapectl(home.path(), &["init"]).status.success());
    let db = home.path().join(".tapectl").join("tapectl.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_backup_event BEFORE INSERT ON events
             WHEN NEW.action = 'db_backup' BEGIN SELECT RAISE(ABORT, 'not today'); END;",
        )
        .unwrap();
    for json in [false, true] {
        let to = home.path().join(format!("b-{json}.db"));
        let mut args = vec!["db", "backup", to.to_str().unwrap()];
        if json {
            args.insert(0, "--json");
        }
        let out = run_tapectl(home.path(), &args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
        if json {
            let doc: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(doc["check"], "ok", "{doc}");
        } else {
            assert!(stdout.contains("database backed up to"), "{stdout}");
        }
        assert!(
            stderr.contains(&format!(
                "warning: the backup at {} is complete and checked; only its record in the \
                 catalog could not be written (",
                to.display()
            )) && stderr.contains("not today")
                && stderr.contains("the backup-age check will not count it"),
            "{stderr}"
        );
        let copy = rusqlite::Connection::open(&to).unwrap();
        let ok: String = copy
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
    }
}

/// The whole life of an import not settled, through the binary: `db import`
/// ends by saying so, `status` has its one line (and `--json` no key for
/// it), `audit` warns by name, `volume retire` of the other copy's volume is
/// refused, and `db settle-import` asks: refused with no terminal and no
/// `--yes`, a dry run changes nothing, and after `--yes` all of them are
/// quiet and a second one has nothing to settle.
#[test]
fn settle_needs_the_operators_word() {
    let home = TempDir::new().expect("tempdir");
    let tapectl = |args: &[&str]| -> (i32, String, String) {
        let out = run_tapectl(home.path(), args);
        (
            out.status.code().expect("an exit code"),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let ok = |args: &[&str]| -> String {
        let (code, stdout, stderr) = tapectl(args);
        assert_eq!(code, 0, "{args:?}: {stdout}{stderr}");
        stdout
    };
    ok(&["init"]);
    let db = home.path().join(".tapectl").join("tapectl.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO units (uuid, name, tenant_id, status)
                 VALUES ('u1', 'photos', 1, 'active');
             INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 VALUES (1, 1, 'full', 'current', '/src');
             INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (1, 'staged', 1000);
             INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('HERE', 'uuid-h', 'lto', 'lto0', 1000, 'sealed'),
                        ('BACK', 'uuid-b', 'lto', 'lto0', 1000, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (1, 1, 1, 'completed'), (1, 1, 2, 'completed');",
        )
        .unwrap();
    let (code, stdout, _) = tapectl(&["db", "settle-import"]);
    assert_eq!(
        (code, stdout.trim()),
        (0, "no import waits to be settled"),
        "control"
    );
    let backup = home.path().join("b.db");
    let backup = backup.to_str().unwrap();
    ok(&["db", "backup", backup]);
    ok(&["--yes", "volume", "retire", "BACK"]);
    let said = ok(&["--yes", "db", "import", backup]);
    assert!(
        said.trim_end()
            .ends_with("say so: `tapectl db settle-import`")
            && said.contains("volume \"BACK\" was retired"),
        "{said}"
    );

    let status = ok(&["status"]);
    let line = status
        .lines()
        .find(|l| l.starts_with("catalog: imported "))
        .unwrap_or_else(|| panic!("the line: {status}"));
    assert!(
        line.ends_with(", not settled (1 volume brought back into service): tapectl audit"),
        "{line}"
    );
    let doc = ok(&["--json", "status"]);
    assert!(
        !doc.contains("settle") && !doc.contains("\"import"),
        "no key for it: {doc}"
    );
    let warned = || -> usize {
        let (code, stdout, stderr) = tapectl(&["--json", "audit"]);
        assert!(code == 1 || code == 2, "{stdout}{stderr}");
        stdout.matches("catalog_imported").count()
    };
    assert!(warned() >= 1, "audit names it");
    let (code, _, stderr) = tapectl(&["--yes", "volume", "retire", "HERE"]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("tapectl db settle-import") && stderr.contains("BACK"),
        "{stderr}"
    );

    let (code, stdout, stderr) = tapectl(&["db", "settle-import"]);
    assert_eq!(code, 2, "{stdout}{stderr}");
    assert!(stderr.contains("volume \"BACK\" was retired"), "{stderr}");
    let (code, stdout, _) = tapectl(&["--json", "db", "settle-import"]);
    let doc: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["settled"], 0, "{doc}");
    assert_eq!(doc["volumes"][0]["label"], "BACK", "{doc}");
    let dry = ok(&["--dry-run", "db", "settle-import"]);
    assert!(
        dry.starts_with("would settle, with no changes made:") && dry.contains("BACK"),
        "{dry}"
    );
    // The first thing it says: the tapes written since the backup.
    assert!(
        dry.lines().nth(1).is_some_and(|l| {
            l.contains("First rebuild from each tape written since the backup was made (`tapectl catalog rebuild --from-volume --device <DEVICE> --key <KEY>`)")
        }),
        "{dry}"
    );
    assert!(warned() >= 1, "nothing above settled it");

    let doc: serde_json::Value =
        serde_json::from_str(ok(&["--json", "--yes", "db", "settle-import"]).trim()).unwrap();
    assert_eq!(doc["settled"], 1, "{doc}");
    assert_eq!(warned(), 0, "settled");
    assert!(!ok(&["status"]).contains("catalog: imported"));
    assert_eq!(
        ok(&["db", "settle-import"]).trim(),
        "no import waits to be settled"
    );
    ok(&["--yes", "volume", "retire", "HERE"]);
}

/// Runbook C's import, through the binary: over the catalog `init` has just
/// made, every reader says that which volumes came back is not known, and
/// none that no volume did: the dry run, the question, the closing lines,
/// `--json`, `status`, `audit` and `db settle-import`.
#[test]
fn an_import_into_a_home_made_anew_never_says_nothing_came_back() {
    let run = |home: &TempDir, args: &[&str]| -> (i32, String, String) {
        let out = run_tapectl(home.path(), args);
        (
            out.status.code().expect("an exit code"),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let lost = TempDir::new().expect("tempdir");
    assert_eq!(run(&lost, &["init"]).0, 0);
    rusqlite::Connection::open(lost.path().join(".tapectl").join("tapectl.db"))
        .unwrap()
        .execute_batch(
            "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes, status)
                 VALUES ('GONE', 'uuid-g', 'lto', 'lto0', 1000, 'sealed'),
                        ('HERE', 'uuid-h', 'lto', 'lto0', 1000, 'sealed');",
        )
        .unwrap();
    let kit = lost.path().join("catalog.db");
    let kit = kit.to_str().unwrap();
    assert_eq!(run(&lost, &["db", "backup", kit]).0, 0);

    let home = TempDir::new().expect("tempdir");
    assert_eq!(run(&home, &["init"]).0, 0);
    let named = "no record of volumes \"GONE\", \"HERE\"";
    let (code, dry, _) = run(&home, &["--dry-run", "db", "import", kit]);
    assert!(code == 0 && dry.contains(named), "{dry}");
    let (code, dry, stderr) = run(&home, &["--json", "--dry-run", "db", "import", kit]);
    let doc: serde_json::Value = serde_json::from_str(dry.trim()).unwrap();
    assert!(code == 0 && doc["returned_to_service"].is_null(), "{doc}");
    assert!(stderr.contains(named), "{stderr}");
    let (code, _, stderr) = run(&home, &["db", "import", kit]);
    assert!(code == 2 && stderr.contains(named), "{stderr}");

    let (code, said, _) = run(&home, &["--yes", "db", "import", kit]);
    assert!(code == 0 && said.contains(named), "{said}");
    assert!(
        said.contains("from your own record")
            && said.contains("a command that gives a copy up says so before it asks"),
        "{said}"
    );
    assert!(!said.contains("be compared"), "{said}");

    let (_, status, _) = run(&home, &["status"]);
    assert!(
        status.contains("not settled (what came back into service may be no copy any more)"),
        "{status}"
    );
    let (_, audit, _) = run(&home, &["--json", "audit"]);
    assert!(
        audit.contains("what it brought back into service may be no copy any more"),
        "{audit}"
    );
    let (_, settle, _) = run(&home, &["--dry-run", "db", "settle-import"]);
    assert!(
        settle.contains(named) && settle.contains("may be no copy any more"),
        "{settle}"
    );
    for said in [&audit, &settle] {
        assert!(!said.contains("no volume it brought back"), "{said}");
    }

    // Again, over what the first one left: still not known, and said.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (code, again, stderr) = run(&home, &["--json", "--yes", "db", "import", kit]);
    let doc: serde_json::Value = serde_json::from_str(again.trim()).unwrap();
    assert!(code == 0 && doc["returned_to_service"].is_null(), "{doc}");
    assert!(stderr.contains("stays unknown after this one"), "{stderr}");
    assert_eq!(run(&home, &["--yes", "db", "settle-import"]).0, 0);
    let (_, audit, _) = run(&home, &["--json", "audit"]);
    assert!(!audit.contains("catalog_imported"), "{audit}");
}

/// Review 16 TC-3: `volume import` holds a label to the rule every other
/// label passes (`volume init`, `collection`): an empty label, a path, a
/// padded one are refused with exit 2 and no row. And the capacity it prints
/// is the one it parsed, in bytes, as `cartridge register` prints it (item
/// 365 Q8), so `--capacity 2500` reads as 2.5 kB and not as the text typed.
#[test]
fn volume_import_refuses_a_bad_label_and_echoes_the_parsed_capacity() {
    let home = TempDir::new().unwrap();
    let out = run_tapectl(home.path(), &["init", "--no-escrow"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for bad in ["", "../evil", "a/b", " pad "] {
        for dry in [false, true] {
            let mut args = vec!["volume", "import", bad, "--generation", "LTO-6"];
            if dry {
                args.push("--dry-run");
            }
            let out = run_tapectl(home.path(), &args);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "{bad:?} dry={dry}: {err}");
            assert!(err.contains("invalid volume label"), "{bad:?}: {err}");
        }
    }
    let conn = tapectl::db::open(&home.path().join(".tapectl").join("tapectl.db")).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM volumes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0, "a refused label writes no row");
    drop(conn);

    // The control, and the echo.
    let out = run_tapectl(
        home.path(),
        &[
            "volume",
            "import",
            "OLD9",
            "--generation",
            "LTO-6",
            "--capacity",
            "2500",
        ],
    );
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("(2500 bytes)"), "{said}");
    let out = run_tapectl(
        home.path(),
        &["volume", "import", "OLD10", "--generation", "LTO-6"],
    );
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("(2500000000000 bytes), the LTO-6 default"),
        "{said}"
    );
}
