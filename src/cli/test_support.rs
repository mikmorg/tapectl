//! Tests that drive several commands together, and the fixtures and
//! helpers the noun modules' own tests share (`crate::cli::test_support`).
//! Test code only: `cli/mod.rs` declares it `#[cfg(test)]`. Moved here
//! whole from `cli/operations.rs`'s `tests` module when A6 deleted that file
//! (its production code had gone to the nouns' modules before).

use std::path::Path;

use rusqlite::params;
use rusqlite::Connection;

use crate::cli::Globals;
use crate::config::Config;
use crate::destructive::BEFORE_THE_COMMIT;
use crate::error::TapectlError;

use crate::cli::cartridge::command_tests::cartridge_retire;
use crate::cli::cartridge::{cartridge_mark_erased, cartridge_retire, cartridge_unretire};
use crate::cli::snapshot::command_tests::{
    delete_dry_run, insert_volume, insert_write, setup_deletable_snapshot, snapshot_rows,
};
use crate::cli::snapshot::snapshot_delete;
use crate::cli::snapshot::{snapshot_mark_reclaimable, snapshot_purge};
use crate::cli::unit::command_tests::status_of_unit;
use crate::cli::unit::unit_mark_tape_only;
use crate::cli::volume::{volume_retire, volume_unretire};

pub(crate) fn insert_file(
    conn: &Connection,
    snapshot_id: i64,
    path: &str,
    size: i64,
    sha256: &str,
) {
    crate::db::files::fixture::insert(conn, snapshot_id, path, size, "regular", Some(sha256));
}

pub(crate) mod volume_retire_consent {
    use super::*;
    use crate::cli::volume::retire::tests::volume_retire_consent::{setup_sealed, volume_status};

    /// tenant + unit + snapshot + stage_set + a volume `label` with a
    /// completed write of that stage_set to it. When `with_other_copy`,
    /// the same stage_set is also completed-written to a second volume,
    /// so the unit keeps one copy after `label` is retired (not at
    /// risk). Returns (conn, retiring_volume_id).
    /// `pub(super)` since ADR-0011: `cartridge_retire`'s tests reuse
    /// this exact shape, and a second copy of it would be a second
    /// coverage fixture that could drift from this one.
    pub(crate) fn setup_volume_with_one_unit(
        label: &str,
        with_other_copy: bool,
    ) -> (Connection, i64) {
        let conn = crate::db::open_memory().unwrap();
        let vol_id = seed_volume_with_one_unit(&conn, label, with_other_copy);
        (conn, vol_id)
    }

    /// [`setup_volume_with_one_unit`]'s rows, seeded into `conn` (A-2,
    /// #613: the floor's race tests need a catalog on a file, which a
    /// second connection can open). Returns the retiring volume's id.
    pub(crate) fn seed_volume_with_one_unit(
        conn: &Connection,
        label: &str,
        with_other_copy: bool,
    ) -> i64 {
        conn.execute(
            "INSERT INTO tenants (name, is_operator, status) VALUES ('t', 0, 'active')",
            [],
        )
        .unwrap();
        let tid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO units (uuid, name, tenant_id, checksum_mode, encrypt, status)
             VALUES ('u1', 'unitA', ?1, 'mtime_size', 1, 'active')",
            params![tid],
        )
        .unwrap();
        let unit_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 1, 'full', 'current', '/src')",
            params![unit_id],
        )
        .unwrap();
        let snap_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap_id],
        )
        .unwrap();
        let stage_set_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
             VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'active')",
            params![label],
        )
        .unwrap();
        let vol_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
             VALUES (?1, ?2, ?3, 'completed')",
            params![stage_set_id, snap_id, vol_id],
        )
        .unwrap();

        if with_other_copy {
            // 'sealed', not 'active' -- post-#89 the "other copy" only
            // counts toward coverage if it is currently sealed, so an
            // 'active' (never-sealed) stand-in would no longer satisfy
            // `proceeds_without_any_consent_gate_when_no_unit_is_at_risk`
            // below for the reason the test intends.
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type, capacity_bytes, status)
                 VALUES ('OTHER-VOL', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                [],
            )
            .unwrap();
            let other_vol_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![stage_set_id, snap_id, other_vol_id],
            )
            .unwrap();
        }

        vol_id
    }

    /// Issue #544 part 2 (ADR-0012 item 249): the refusal's "give the
    /// version up" line is run, as printed, in the state that printed
    /// it. The version at stake is the unit's only current version, which
    /// `snapshot mark-reclaimable` releases only under `--force`; the
    /// line used to leave it out, so the command it named was refused.
    /// Run, it releases the version, and the retire then goes through.
    #[test]
    fn tier3_release_line_runs_in_the_state_that_printed_it() {
        use clap::Parser;
        let (conn, vol_id) = setup_sealed("L6-GIVEUP", 0);
        let msg = volume_retire(
            &conn,
            &Config::default(),
            "L6-GIVEUP",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect_err("Tier 3 must fire")
        .to_string();
        assert!(msg.contains("There is no --force for this"), "{msg}");
        let line = crate::cli::remedy_commands::named_commands(&msg, &[])
            .into_iter()
            .find(|c| c.starts_with("tapectl snapshot mark-reclaimable"))
            .unwrap_or_else(|| panic!("no release line in: {msg}"));
        let cli = crate::cli::Cli::try_parse_from(line.split_whitespace())
            .unwrap_or_else(|e| panic!("{line}: {e}"));
        let crate::cli::Commands::Snapshot {
            command:
                crate::cli::snapshot::SnapshotCommands::MarkReclaimable {
                    name,
                    version,
                    force,
                },
        } = cli.command
        else {
            panic!("{line} is not snapshot mark-reclaimable");
        };
        snapshot_mark_reclaimable(
            &conn,
            &Config::default(),
            &name,
            version,
            force,
            Globals::default(),
        )
        .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
        volume_retire(
            &conn,
            &Config::default(),
            "L6-GIVEUP",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect("with the version given up, nothing is at stake");
        assert_eq!(volume_status(&conn, vol_id), "retired");
    }

    /// Issue #544 part 2, the other branch: where a newer current
    /// version supersedes the one at stake, `snapshot mark-reclaimable`
    /// needs no `--force`, and the line carries none, so the command
    /// keeps its own Tier-2 question about that newer version. Here the
    /// newer version has its copies, so the line, run as printed, needs
    /// no answer and releases the version.
    #[test]
    fn tier3_release_line_has_no_force_where_a_newer_version_supersedes() {
        use clap::Parser;
        let (conn, vol_id) = setup_sealed("L6-OLDER", 0);
        let unit_id: i64 = conn
            .query_row("SELECT id FROM units WHERE name = 'unitA'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
             VALUES (?1, 2, 'full', 'current', '/src')",
            params![unit_id],
        )
        .unwrap();
        let snap2 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stage_sets (snapshot_id, status, slice_size) VALUES (?1, 'staged', 524288)",
            params![snap2],
        )
        .unwrap();
        let set2 = conn.last_insert_rowid();
        for label in ["L6-NEW-A", "L6-NEW-B"] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            let other = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 VALUES (?1, ?2, ?3, 'completed')",
                params![set2, snap2, other],
            )
            .unwrap();
        }

        let msg = volume_retire(
            &conn,
            &Config::default(),
            "L6-OLDER",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect_err("v1's last copy is Tier 3")
        .to_string();
        let line = crate::cli::remedy_commands::named_commands(&msg, &[])
            .into_iter()
            .find(|c| c.starts_with("tapectl snapshot mark-reclaimable"))
            .unwrap_or_else(|| panic!("no release line in: {msg}"));
        assert_eq!(line, "tapectl snapshot mark-reclaimable unitA --version 1");
        let cli = crate::cli::Cli::try_parse_from(line.split_whitespace()).unwrap();
        let crate::cli::Commands::Snapshot {
            command:
                crate::cli::snapshot::SnapshotCommands::MarkReclaimable {
                    name,
                    version,
                    force,
                },
        } = cli.command
        else {
            panic!("{line} is not snapshot mark-reclaimable");
        };
        assert!(!force);
        snapshot_mark_reclaimable(
            &conn,
            &Config::default(),
            &name,
            version,
            force,
            Globals::default(),
        )
        .unwrap_or_else(|e| panic!("`{line}` was refused: {e}"));
        volume_retire(
            &conn,
            &Config::default(),
            "L6-OLDER",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect("with v1 given up, nothing is at stake");
        assert_eq!(volume_status(&conn, vol_id), "retired");
    }
}

/// What `main` makes of `err` for the command line `argv` (#618's pins,
/// owed before R3 moves the command): the exit code its error contract
/// gives, the JSON payload the error carries (`None` for a plain
/// error), and the one document `--json` prints on stdout (ADR-0012
/// item 212), built the way `main` builds it.
pub(crate) fn as_main_reports_it(
    argv: &[&str],
    err: TapectlError,
) -> (i32, Option<serde_json::Value>, serde_json::Value) {
    use clap::Parser;
    let cli = crate::cli::Cli::try_parse_from(argv).expect("the command line parses");
    assert!(cli.json, "the pin is of the --json run: {argv:?}");
    let err = anyhow::Error::from(err);
    let code = crate::cli::error_contract(&cli.command).exit_code(&err);
    let payload = crate::error::json_payload(&err).cloned();
    let text = crate::error::render(&err, None);
    let document = crate::error::json_error_document(&text, code, payload.as_ref());
    (code, payload, document)
}

/// The keys of a JSON object, sorted.
pub(crate) fn json_keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .unwrap_or_else(|| panic!("a JSON object: {value}"))
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// ADR-0011 / issue #148: `cartridge retire` — the writer
/// `retired_permanent` never had.
///
/// Same no-real-stdin discipline as `volume_retire_consent` above:
/// `cartridge_retire` asks for consent on EVERY call (retiring a medium
/// is a declaration, not merely a risk), so every test here passes
/// `force` or `assume_yes`, both of which short-circuit `confirm()`
/// before it can touch stdin — or asserts the non-interactive refusal,
/// which `cli::consent`'s own tests prove never reads stdin either.
/// ADR-0011, "Retiring a volume frees its cartridge": until ADR-0010's
/// binding, no volume knew which cartridge it was on, so only
/// `compact-finish` ever wrote `pending_erase`. `volume retire` is named
/// as a writer of it in the lifecycle diagram and finally is one.
/// A-2 with LC-1 (#613; ADR-0012 item 323): the retire family's
/// last-copy floor is read again inside the transaction that commits the
/// change. Each test answers the prompt (`--yes`), then, between the
/// prompt and the commit, another connection on the same catalog file
/// retires the unit's other copy with an ordinary `volume retire` (which
/// passes its own floor, since this command's volume still counts). The
/// command must then refuse and change nothing.
pub(crate) mod floor_read_again {
    use super::*;
    use crate::cli::volume::retire::tests::floor_read_again::{
        assert_says_what_changed, events_on, retire_the_other_copy_before_the_commit, status_of,
        world,
    };

    #[test]
    fn cartridge_retire_refuses_when_the_other_copy_went_before_the_commit() {
        let (conn, db_file, a, other, cart, _tmp) = world();
        retire_the_other_copy_before_the_commit(&db_file);
        let run = cartridge_retire(
            &conn,
            &Config::default(),
            "BC-RET",
            Some("worn"),
            false,
            Globals {
                yes: true,
                ..Globals::default()
            },
        );
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        let msg = run
            .expect_err("both last copies retired: the floor must be read again")
            .to_string();
        assert_says_what_changed(&msg);
        assert_eq!(
            status_of(&conn, "volumes", other),
            "retired",
            "the race ran"
        );
        assert_eq!(status_of(&conn, "volumes", a), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        let notes: Option<String> = conn
            .query_row("SELECT notes FROM cartridges WHERE id = ?1", [cart], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(notes, None, "the reason is not appended either");
        assert_eq!(events_on(&conn, "volume", a), 0);
        assert_eq!(events_on(&conn, "cartridge", cart), 0);
    }

    #[test]
    fn cartridge_mark_erased_refuses_when_the_other_copy_went_before_the_commit() {
        let (conn, db_file, a, other, cart, _tmp) = world();
        retire_the_other_copy_before_the_commit(&db_file);
        // `--force`: the cartridge is `in_use`, so the Tier-2 prompt is
        // asked and answered.
        let run = cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC-RET",
            true,
            Globals::default(),
        );
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        let msg = run
            .expect_err("both last copies gone: the floor must be read again")
            .to_string();
        assert_says_what_changed(&msg);
        assert_eq!(
            status_of(&conn, "volumes", other),
            "retired",
            "the race ran"
        );
        assert_eq!(status_of(&conn, "volumes", a), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        let open: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cartridge_volumes
                 WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                [cart],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 1, "the mount stays open");
        assert_eq!(events_on(&conn, "volume", a), 0);
        assert_eq!(events_on(&conn, "cartridge", cart), 0);
    }

    /// #618's pin, owed before R3 moves `cartridge retire`: under
    /// `--json`, the refusal from the floor read again at the commit
    /// carries the payload `{barcode, status, consent, reason}` and no
    /// more (no `affected_units` or `at_risk_units`, which the refusals
    /// before the prompt carry), `status` being what was read before the
    /// prompt, and `main` exits 2 with it.
    #[test]
    fn cartridge_retire_refusal_at_the_commit_under_json_is_pinned() {
        let (conn, db_file, a, other, cart, _tmp) = world();
        retire_the_other_copy_before_the_commit(&db_file);
        let run = cartridge_retire(
            &conn,
            &Config::default(),
            "BC-RET",
            Some("worn"),
            false,
            Globals {
                json: true,
                yes: true,
                ..Globals::default()
            },
        );
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        let err = run.expect_err("both last copies retired: the floor must be read again");
        let reason = err.to_string();
        assert_says_what_changed(&reason);

        let (code, payload, document) = super::as_main_reports_it(
            &[
                "tapectl",
                "--json",
                "--yes",
                "cartridge",
                "retire",
                "BC-RET",
                "--reason",
                "worn",
            ],
            err,
        );
        assert_eq!(code, crate::error::EXIT_ERROR);
        assert_eq!(code, 2);
        let payload = payload.expect("the refusal carries a JSON payload");
        assert_eq!(
            super::json_keys(&payload),
            ["barcode", "consent", "reason", "status"]
        );
        assert_eq!(payload["barcode"], "BC-RET");
        assert_eq!(payload["status"], "in_use");
        assert_eq!(payload["consent"], "refused");
        assert_eq!(payload["reason"], reason.as_str());
        assert_eq!(
            super::json_keys(&document),
            [
                "barcode",
                "consent",
                "error",
                "exit_code",
                "reason",
                "status"
            ]
        );
        assert_eq!(document["exit_code"], 2);

        assert_eq!(
            status_of(&conn, "volumes", other),
            "retired",
            "the race ran"
        );
        assert_eq!(status_of(&conn, "volumes", a), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        assert_eq!(events_on(&conn, "cartridge", cart), 0);
    }

    /// #618's pin, owed before R3 moves `cartridge mark-erased`: the same
    /// as `cartridge retire`'s above, `{barcode, status, consent,
    /// reason}`, exit 2.
    #[test]
    fn cartridge_mark_erased_refusal_at_the_commit_under_json_is_pinned() {
        let (conn, db_file, a, other, cart, _tmp) = world();
        retire_the_other_copy_before_the_commit(&db_file);
        // `--force`: the cartridge is `in_use`, so the Tier-2 prompt is
        // asked and answered.
        let run = cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC-RET",
            true,
            Globals {
                json: true,
                ..Globals::default()
            },
        );
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
        let err = run.expect_err("both last copies gone: the floor must be read again");
        let reason = err.to_string();
        assert_says_what_changed(&reason);

        let (code, payload, document) = super::as_main_reports_it(
            &[
                "tapectl",
                "--json",
                "cartridge",
                "mark-erased",
                "BC-RET",
                "--force",
            ],
            err,
        );
        assert_eq!(code, crate::error::EXIT_ERROR);
        assert_eq!(code, 2);
        let payload = payload.expect("the refusal carries a JSON payload");
        assert_eq!(
            super::json_keys(&payload),
            ["barcode", "consent", "reason", "status"]
        );
        assert_eq!(payload["barcode"], "BC-RET");
        assert_eq!(payload["status"], "in_use");
        assert_eq!(payload["consent"], "refused");
        assert_eq!(payload["reason"], reason.as_str());
        assert_eq!(
            super::json_keys(&document),
            [
                "barcode",
                "consent",
                "error",
                "exit_code",
                "reason",
                "status"
            ]
        );
        assert_eq!(document["exit_code"], 2);

        assert_eq!(
            status_of(&conn, "volumes", other),
            "retired",
            "the race ran"
        );
        assert_eq!(status_of(&conn, "volumes", a), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        assert_eq!(events_on(&conn, "cartridge", cart), 0);
    }

    /// The control: with nothing changed between the prompt and the
    /// commit, each command commits exactly as before.
    #[test]
    fn with_no_change_before_the_commit_each_command_commits_as_before() {
        let (conn, _db, a, other, cart, _tmp) = world();
        volume_retire(
            &conn,
            &Config::default(),
            "L6-A",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        assert_eq!(status_of(&conn, "volumes", a), "retired");
        assert_eq!(status_of(&conn, "volumes", other), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
        assert_eq!(events_on(&conn, "volume", a), 1);

        let (conn, _db, a, _, cart, _tmp) = world();
        cartridge_retire(
            &conn,
            &Config::default(),
            "BC-RET",
            None,
            false,
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        assert_eq!(status_of(&conn, "volumes", a), "retired");
        assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");

        let (conn, _db, a, _, cart, _tmp) = world();
        cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC-RET",
            true,
            Globals::default(),
        )
        .unwrap();
        assert_eq!(status_of(&conn, "volumes", a), "erased");
        assert_eq!(status_of(&conn, "cartridges", cart), "available");

        let (conn, _db, a, _, cart, _tmp) = world();
        crate::volume::recovery::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
        assert_eq!(status_of(&conn, "volumes", a), "retired");
        assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
    }
}

/// ADR-0012 item 331, "Restate every write": each R3 write is `… WHERE
/// id = ? AND status = <the status read>`, and refuses, exit 2, when no
/// row changed, nothing written. Each race changes, on a second
/// connection between the question and the commit, the status of a row
/// the command writes, in a way the floor read again at the commit (item
/// 323) does not catch: the refusal is the row's, not the floor's.
pub(crate) mod every_write_restates_the_status_it_read {
    use super::*;
    use crate::cli::snapshot::command_tests::every_write_restates_the_status_it_read::snapshot_status;
    use crate::cli::volume::retire::tests::floor_read_again::{status_of, world};

    /// Between the question and the commit: `sql` on a second
    /// connection to the catalog file, which must change a row.
    pub(crate) fn before_the_commit_run(db_file: &Path, sql: &'static str) {
        let db_file = db_file.to_path_buf();
        BEFORE_THE_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let other = crate::db::open(&db_file).unwrap();
                let changed = other.execute(sql, []).unwrap();
                assert!(changed >= 1, "the race ran: {sql}");
            }));
        });
    }

    /// Between the question and the commit: `step` with a second
    /// connection to the catalog file, as another terminal would run a
    /// command.
    pub(crate) fn before_the_commit_on_another_connection(
        db_file: &Path,
        step: impl FnOnce(&Connection) + 'static,
    ) {
        let db_file = db_file.to_path_buf();
        BEFORE_THE_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let other = crate::db::open(&db_file).unwrap();
                step(&other);
            }));
        });
    }

    pub(crate) fn take_the_hook() {
        BEFORE_THE_COMMIT.with(|hook| hook.borrow_mut().take());
    }

    pub(crate) fn events(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap()
    }

    pub(crate) fn events_by_action(conn: &Connection, action: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE action = ?1",
            params![action],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The refusal: the act, that the row changed since the question was
    /// answered, the row and the two statuses, and that nothing was
    /// changed; never the floor's words.
    pub(crate) fn assert_the_row_changed(msg: &str, act: &str, row: &str, read: &str, found: &str) {
        assert!(
            msg.starts_with(&format!(
                "cannot {act}: the row changed since the question was answered. {row} (the "
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("was read as {read} and is {found} now")),
            "{msg}"
        );
        assert!(msg.ends_with("Nothing was changed."), "{msg}");
        assert!(!msg.contains("LAST eligible copy"), "not the floor: {msg}");
    }

    /// The exit code `main` gives the refusal, under `--json` (its
    /// document pinned where a test asks for it).
    pub(crate) fn exit_code_of(argv: &[&str], err: TapectlError) -> i32 {
        super::as_main_reports_it(argv, err).0
    }

    #[test]
    fn compact_finish_refuses_when_its_volume_changed_before_the_commit() {
        let (conn, db_file, a, _, cart, _tmp) = world();
        before_the_commit_run(
            &db_file,
            "UPDATE volumes SET status = 'active' WHERE label = 'L6-A'",
        );
        let run = crate::volume::recovery::compact_finish(&conn, &Config::default(), "L6-A", true);
        take_the_hook();
        let err = run.expect_err("L6-A changed: the write matches nothing");
        assert_the_row_changed(
            &err.to_string(),
            "retire volume \"L6-A\" (compact-finish)",
            "volume \"L6-A\"",
            "sealed",
            "active",
        );
        assert_eq!(status_of(&conn, "volumes", a), "active", "the race ran");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        assert_eq!(events(&conn), 0);
        assert_eq!(
            exit_code_of(
                &["tapectl", "--json", "volume", "compact-finish", "L6-A"],
                err
            ),
            2
        );
    }

    /// The control: with a change before the commit that leaves every
    /// status the commands read as it was (another table's row, on
    /// another connection), each command commits as before.
    #[test]
    fn with_the_statuses_unchanged_at_the_commit_each_command_commits() {
        let unrelated = "UPDATE tenants SET status = 'active'";

        let (conn, db_file, a, _, cart, _tmp) = world();
        before_the_commit_run(&db_file, unrelated);
        volume_retire(
            &conn,
            &Config::default(),
            "L6-A",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "volumes", a), "retired");
        assert_eq!(status_of(&conn, "cartridges", cart), "pending_erase");
        before_the_commit_run(&db_file, unrelated);
        volume_unretire(&conn, "L6-A", Globals::default()).unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "volumes", a), "sealed");
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");

        let (conn, db_file, a, _, cart, _tmp) = world();
        before_the_commit_run(&db_file, unrelated);
        cartridge_retire(
            &conn,
            &Config::default(),
            "BC-RET",
            None,
            false,
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "cartridges", cart), "retired_permanent");
        assert_eq!(status_of(&conn, "volumes", a), "retired");
        before_the_commit_run(&db_file, unrelated);
        cartridge_unretire(&conn, "BC-RET", Globals::default()).unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "cartridges", cart), "in_use");
        assert_eq!(status_of(&conn, "volumes", a), "sealed");

        let (conn, db_file, a, _, cart, _tmp) = world();
        before_the_commit_run(&db_file, unrelated);
        cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC-RET",
            true,
            Globals::default(),
        )
        .unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "cartridges", cart), "available");
        assert_eq!(status_of(&conn, "volumes", a), "erased");

        let (conn, db_file, a, _, _, _tmp) = world();
        before_the_commit_run(&db_file, unrelated);
        crate::volume::recovery::compact_finish(&conn, &Config::default(), "L6-A", true).unwrap();
        take_the_hook();
        assert_eq!(status_of(&conn, "volumes", a), "retired");

        let (conn, db_file, _, _, _, _tmp) = world();
        before_the_commit_run(&db_file, unrelated);
        unit_mark_tape_only(&conn, &Config::default(), "unitA", true, false).unwrap();
        take_the_hook();
        assert_eq!(status_of_unit(&conn, "unitA"), "tape_only");
        before_the_commit_run(&db_file, unrelated);
        snapshot_mark_reclaimable(
            &conn,
            &Config::default(),
            "unitA",
            1,
            true,
            Globals::default(),
        )
        .unwrap();
        take_the_hook();
        assert_eq!(snapshot_status(&conn), "reclaimable");
        before_the_commit_run(&db_file, unrelated);
        snapshot_purge(&conn, "unitA", 1, false).unwrap();
        take_the_hook();
        assert_eq!(snapshot_status(&conn), "purged");
    }
}

/// ADR-0008 Tier 3 has no exception (`volume rewrite` was the last, removed
/// in 2.5.0). Each command that gives a volume up refuses the one that holds
/// a version's only copy, `--yes` and `--force` both given, and changes
/// nothing. `tests/last_copy_floor.rs` holds that these are all of them.
#[test]
fn every_command_that_gives_a_volume_up_refuses_the_only_copy() {
    let yes = || Globals {
        yes: true,
        ..Globals::default()
    };
    let config = Config::default();
    type Run<'a> = &'a dyn Fn(&Connection) -> crate::error::Result<()>;
    let commands: [(&str, Run<'_>); 4] = [
        ("volume retire", &|c| {
            volume_retire(c, &config, "L6-CART", yes())
        }),
        ("volume compact-finish", &|c| {
            crate::volume::recovery::compact_finish(c, &config, "L6-CART", true).map(|_| ())
        }),
        ("cartridge retire", &|c| {
            cartridge_retire(c, &config, "BC-RET", None, true, yes())
        }),
        ("cartridge mark-erased", &|c| {
            cartridge_mark_erased(c, &config, "BC-RET", true, yes())
        }),
    ];
    for (command, run) in commands {
        let statuses = |c: &Connection| -> (String, String) {
            c.query_row(
                "SELECT (SELECT status FROM volumes WHERE label = 'L6-CART'), status
                   FROM cartridges WHERE barcode = 'BC-RET'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let sealed = |other_copy: bool| {
            let (conn, _, _) = cartridge_retire::setup(other_copy);
            conn.execute("UPDATE volumes SET status = 'sealed'", [])
                .unwrap();
            conn
        };
        let conn = sealed(false);
        let before = statuses(&conn);
        let said = run(&conn).expect_err("the only copy").to_string();
        assert!(said.contains("LAST eligible copy"), "{command}: {said}");
        assert_eq!(statuses(&conn), before, "{command}");
        // The positive control: with a copy elsewhere it gives the volume up.
        let conn = sealed(true);
        run(&conn).unwrap_or_else(|e| panic!("{command}: {e}"));
        assert_ne!(statuses(&conn), before, "{command}");
    }
}

/// The owner's ruling of 2026-12-23: while an import is not settled, no
/// command gives up a volume whose version's only other copies are on
/// volumes that import brought back into service. Each of the four asks the
/// one floor; `--yes` and `--force` given, it refuses with nothing changed,
/// and each way out its words name is followed to its end.
mod while_an_import_is_not_settled {
    use super::*;
    use crate::db::marks::{record_import, settle_imports, ImportRecord, ReturnedVolume};

    type Command = fn(&Connection) -> crate::error::Result<()>;

    fn yes() -> Globals {
        Globals {
            yes: true,
            ..Globals::default()
        }
    }

    fn retire(c: &Connection, label: &str) -> crate::error::Result<()> {
        volume_retire(c, &Config::default(), label, yes())
    }

    /// `L6-CART` on cartridge `BC-RET` and `OTHER-VOL`, sealed, a copy of
    /// unitA v1 each; `returned` were brought back by an import.
    fn world(returned: &[&str]) -> Connection {
        let (conn, _, _) = cartridge_retire::setup(true);
        conn.execute("UPDATE volumes SET status = 'sealed'", [])
            .unwrap();
        let returned = returned
            .iter()
            .map(|label| ReturnedVolume {
                volume_id: conn
                    .query_row("SELECT id FROM volumes WHERE label = ?1", [label], |r| {
                        r.get(0)
                    })
                    .unwrap(),
                label: label.to_string(),
                was: "retired".into(),
            })
            .collect();
        let record = ImportRecord {
            compared: true,
            detail: "kept".into(),
            newest_record: None,
            replaced_newest_record: None,
            returned,
        };
        record_import(&conn, "S1", "/b/old.db", &record).unwrap();
        conn
    }

    fn statuses(c: &Connection) -> Vec<String> {
        c.prepare(
            "SELECT label || '=' || status FROM volumes UNION ALL
             SELECT barcode || '=' || status FROM cartridges ORDER BY 1",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    fn holds(command: &str, run: Command) {
        let conn = world(&["OTHER-VOL"]);
        let before = statuses(&conn);
        let said = run(&conn).expect_err("in doubt").to_string();
        for part in [
            "every other copy of unit \"unitA\" v1 is in doubt",
            "from /b/old.db, and that import is not settled",
            "volume \"OTHER-VOL\" (retired in the catalog the import replaced)",
            "There is no --force for this, and --yes does not reach it. Nothing was changed.",
            "    tapectl volume verify OTHER-VOL --device <DEVICE>\n",
            "    tapectl db settle-import\n",
            "    tapectl volume retire OTHER-VOL\n",
            "\"L6-CART\" then holds the last copy",
        ] {
            assert!(said.contains(part), "{command}: {part}\n{said}");
        }
        assert_eq!(statuses(&conn), before, "{command}");

        // The first way out: the tapes read, the import settled.
        settle_imports(&conn).unwrap();
        run(&conn).unwrap_or_else(|e| panic!("{command}: {e}"));
        assert_ne!(statuses(&conn), before, "{command}");

        // The second: the doubtful one given up first. This one is then the
        // last copy, and is refused as one, whose own words name a new copy.
        let conn = world(&["OTHER-VOL"]);
        retire(&conn, "OTHER-VOL").expect("L6-CART is sound");
        let said = run(&conn).expect_err("the last copy").to_string();
        assert!(said.contains("LAST eligible copy"), "{command}: {said}");

        // Brought back itself, its copies elsewhere sound: it goes.
        let conn = world(&["L6-CART"]);
        run(&conn).unwrap_or_else(|e| panic!("{command}: {e}"));

        // Both brought back: giving the other up first is no way out, and
        // is not offered. A copy found on a tape written since is.
        let conn = world(&["L6-CART", "OTHER-VOL"]);
        let said = run(&conn).expect_err("both in doubt").to_string();
        assert!(
            !said.contains("tapectl volume retire OTHER-VOL")
                && said.contains("tapectl catalog rebuild --from-volume --device <DEVICE>"),
            "{command}: {said}"
        );
        let other = retire(&conn, "OTHER-VOL")
            .expect_err("circular")
            .to_string();
        assert!(other.contains("is in doubt"), "{other}");
        conn.execute_batch(
            "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
                 VALUES ('LATER', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT stage_set_id, snapshot_id, last_insert_rowid(), 'completed'
                   FROM writes LIMIT 1;",
        )
        .unwrap();
        run(&conn).unwrap_or_else(|e| panic!("{command}: {e}"));
        retire(&conn, "OTHER-VOL").expect("LATER is sound");
    }

    #[test]
    fn volume_retire_refuses_the_last_copy_not_in_doubt() {
        holds("volume retire", |c| retire(c, "L6-CART"));
    }

    #[test]
    fn volume_compact_finish_refuses_the_last_copy_not_in_doubt() {
        holds("volume compact-finish", |c| {
            crate::volume::recovery::compact_finish(c, &Config::default(), "L6-CART", true)
                .map(|_| ())
        });
    }

    #[test]
    fn cartridge_retire_refuses_the_last_copy_not_in_doubt() {
        holds("cartridge retire", |c| {
            cartridge_retire(c, &Config::default(), "BC-RET", None, true, yes())
        });
    }

    #[test]
    fn cartridge_mark_erased_refuses_the_last_copy_not_in_doubt() {
        holds("cartridge mark-erased", |c| {
            cartridge_mark_erased(c, &Config::default(), "BC-RET", true, yes())
        });
    }

    /// Marking a unit tape-only is what permits deleting its source: with
    /// every policy met, copies that rest on a volume the import brought back
    /// are still asked about, in the give-up family's words; where every copy
    /// does, it is refused, and no flag answers that.
    #[test]
    fn mark_tape_only_asks_about_copies_in_doubt_and_refuses_when_all_are() {
        let mut met = Config::default();
        met.defaults.min_copies = 1;
        met.defaults.min_locations = 0;
        met.compaction.tape_only_safety_multiplier = 1;
        let mark = |c: &Connection, yes| unit_mark_tape_only(c, &met, "unitA", yes, false);
        let some = "copies of this unit that may not be there: v1 on volume \"OTHER-VOL\" \
                    (retired in the catalog the import replaced)";
        let every = "every copy of unit \"unitA\" is on a volume an import not settled brought \
                     back, and may not be there: v1 on volume \"L6-CART\" (retired in the \
                     catalog the import replaced), volume \"OTHER-VOL\"";
        for (returned, says, not) in [
            (&["OTHER-VOL"][..], some, "every copy"),
            (&["L6-CART", "OTHER-VOL"], every, "non-interactive session"),
        ] {
            let conn = world(returned);
            let said = mark(&conn, false).expect_err("it asks").to_string();
            for part in [
                "the catalog was imported on",
                "the import is not settled",
                "tapectl db settle-import",
                says,
            ] {
                assert!(said.contains(part), "{returned:?}: {part}\n{said}");
            }
            assert!(!said.contains(not), "{returned:?}: {said}");
            assert_eq!(status_of_unit(&conn, "unitA"), "active");
            // Of some copies it asks; of every one it refuses, flag or not.
            if returned.len() == 1 {
                mark(&conn, true).unwrap();
                assert_eq!(status_of_unit(&conn, "unitA"), "tape_only");
            } else {
                let still = mark(&conn, true).expect_err("no flag").to_string();
                assert_eq!(still, said);
                assert!(said.contains("not by --force, not by --yes"), "{said}");
                assert_eq!(status_of_unit(&conn, "unitA"), "active");
            }
            // Settled, there is nothing to ask.
            let conn = world(returned);
            settle_imports(&conn).unwrap();
            mark(&conn, false).unwrap();
        }

        // An import that brought back no copy of this unit asks nothing;
        // one that was compared with nothing cannot say so.
        let conn = world(&[]);
        mark(&conn, false).unwrap();
        let conn = world(&[]);
        let record = ImportRecord {
            compared: false,
            detail: "there was no catalog here to replace".into(),
            newest_record: None,
            replaced_newest_record: None,
            returned: vec![],
        };
        record_import(&conn, "S1", "/b/older.db", &record).unwrap();
        let said = mark(&conn, false).expect_err("not known").to_string();
        assert!(
            said.contains("may be no copy any more (there was no catalog here to replace)"),
            "{said}"
        );
        mark(&conn, true).unwrap();
    }

    /// A version whose every copy is in doubt beside one with a sound copy:
    /// the unit has a copy, so it asks, and names the version. Released, that
    /// sound copy counts for nothing here, and it is refused.
    #[test]
    fn mark_tape_only_asks_while_another_version_has_a_sound_copy() {
        let mut met = Config::default();
        met.defaults.min_copies = 1;
        met.defaults.min_locations = 0;
        met.compaction.tape_only_safety_multiplier = 1;
        let mark = |c: &Connection, yes| unit_mark_tape_only(c, &met, "unitA", yes, false);
        let conn = world(&["L6-CART", "OTHER-VOL"]);
        conn.execute_batch(
            "INSERT INTO snapshots (unit_id, version, snapshot_type, status, source_path)
                 SELECT unit_id, 2, 'full', 'current', source_path FROM snapshots LIMIT 1;
             INSERT INTO stage_sets (snapshot_id, status, slice_size, num_slices)
                 SELECT MAX(id), 'staged', 1, 0 FROM snapshots;
             INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
                 VALUES ('SOUND', 'lto', 'l', 'LTO-6', 1, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                 SELECT (SELECT MAX(id) FROM stage_sets), (SELECT MAX(id) FROM snapshots),
                        (SELECT MAX(id) FROM volumes), 'completed';",
        )
        .unwrap();
        let said = mark(&conn, false).expect_err("it asks").to_string();
        for part in [
            "non-interactive session",
            "every copy this catalog knows of a version may not be there: v1 on volume",
        ] {
            assert!(said.contains(part), "{part}\n{said}");
        }
        conn.execute(
            "UPDATE snapshots SET status = 'reclaimable' WHERE version = 2",
            [],
        )
        .unwrap();
        let said = mark(&conn, true).expect_err("no flag").to_string();
        assert!(said.contains("every copy of unit \"unitA\""), "{said}");
    }

    /// The one sound copy given up while the prompt waited: the refusal is
    /// read again where the change commits (ADR-0012 item 331).
    #[test]
    fn mark_tape_only_reads_the_import_again_before_it_commits() {
        let conn = world(&["OTHER-VOL"]);
        let plan =
            crate::destructive::unit::plan_mark_tape_only(&conn, &Config::default(), "unitA")
                .unwrap();
        conn.execute(
            "UPDATE volumes SET status = 'retired' WHERE label = 'L6-CART'",
            [],
        )
        .unwrap();
        let commit = crate::destructive::unit::apply_mark_tape_only(&conn, &plan.change).unwrap();
        assert!(matches!(commit, crate::destructive::Commit::FloorMoved(_)));
        assert_eq!(status_of_unit(&conn, "unitA"), "active");
    }

    /// Runbook C to its end: the kit's catalog imported into the home `init`
    /// has just made, which cannot say whether a volume of the kit was given
    /// up since. `unit mark-tape-only` and `volume retire` of what may be the
    /// last real copy, at a floor of 1, both ask; once the import is settled
    /// neither does.
    #[test]
    fn after_runbook_c_giving_up_the_last_real_copy_asks() {
        let mut met = Config::default();
        met.defaults.min_copies = 1;
        met.defaults.min_locations = 0;
        met.compaction.tape_only_safety_multiplier = 1;
        let tmp = tempfile::tempdir().unwrap();
        let kit = tmp.path().join("catalog.db");
        let (conn, _, _) = cartridge_retire::setup(true);
        conn.execute("UPDATE volumes SET status = 'sealed'", [])
            .unwrap();
        conn.execute("VACUUM INTO ?1", [kit.to_str().unwrap()])
            .unwrap();
        for settled in [false, true] {
            let paths = crate::config::TapectlPaths::new(tmp.path().join(format!("h-{settled}")));
            paths.ensure_dirs().unwrap();
            drop(crate::db::open(&paths.db_file).unwrap());
            crate::db::maintenance::db_import(
                &paths,
                kit.to_str().unwrap(),
                false,
                &mut |_: &str, _: &[String]| Ok(()),
            )
            .unwrap();
            let conn = crate::db::open(&paths.db_file).unwrap();
            if settled {
                settle_imports(&conn).unwrap();
                unit_mark_tape_only(&conn, &met, "unitA", false, false).expect("nothing to ask");
                volume_retire(&conn, &met, "L6-CART", Globals::default()).expect("nor here");
                continue;
            }
            let marking = unit_mark_tape_only(&conn, &met, "unitA", false, false);
            let retiring = volume_retire(&conn, &met, "L6-CART", Globals::default());
            for (what, asked) in [("mark-tape-only", marking), ("retire", retiring)] {
                let said = asked.expect_err(what).to_string();
                for part in [
                    "refused: non-interactive session",
                    "the import is not settled",
                    "what it brought back into service may be no copy any more",
                ] {
                    assert!(said.contains(part), "{what}: {part}\n{said}");
                }
            }
            // It asks, and does not refuse.
            volume_retire(&conn, &met, "L6-CART", yes()).unwrap();
        }
    }
}

mod cartridge_mark_erased_consent {
    use super::*;
    use crate::cli::cartridge::command_tests::cartridge_mark_erased_consent::{
        cartridge_status, volume_status,
    };

    /// The positive control for the floor's PLACEMENT, not just its
    /// existence (issue #289): on the ORDINARY retire -> erase ->
    /// mark-erased lifecycle, `volume_retire` already ran this same
    /// floor and, on success, left the volume `'retired'` and freed the
    /// cartridge to `pending_erase` (`free_cartridge_if_last_live`).
    /// `holds_sealed_bytes` excludes a `retired` volume, so
    /// `retire_impacts` returns no `at_stake` rows here and the floor
    /// falls straight through -- proving the unconditional placement
    /// did not make the ordinary reuse path unusable.
    #[test]
    fn mark_erased_still_completes_the_ordinary_pending_erase_lifecycle() {
        let (conn, cart_id, vol_id) = super::cartridge_retire::setup(true);
        // `with_other_copy=true`: the unit keeps a copy elsewhere, so
        // retiring `L6-CART` removes nothing at Tier 3 and `--yes`
        // clears Tier 2 -- reaching `pending_erase` through the REAL
        // lifecycle, not a hand-set status.
        volume_retire(
            &conn,
            &Config::default(),
            "L6-CART",
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .expect("retiring the volume with a copy elsewhere must succeed");
        assert_eq!(
            cartridge_status(&conn, cart_id),
            "pending_erase",
            "retiring the cartridge's only live volume must free it via \
             `free_cartridge_if_last_live`"
        );

        cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            "BC-RET",
            false,
            Globals::default(),
        )
        .expect(
            "the ordinary pending_erase lifecycle must still complete after the Tier-3 \
             floor was made unconditional (issue #289)",
        );
        assert_eq!(cartridge_status(&conn, cart_id), "available");
        assert_eq!(
            volume_status(&conn, vol_id),
            "erased",
            "the volume already retired by `volume retire` must still move to erased"
        );
    }
}

pub(crate) mod volume_unretire_inverse {
    use super::*;
    use crate::cli::volume::retire::tests::volume_unretire_inverse::{
        refused, retire, setup, BARCODE, LABEL,
    };

    /// The cartridge was erased or marked erased: the volume is `erased`.
    #[test]
    fn a_volume_whose_cartridge_was_marked_erased_is_refused() {
        let (conn, _, _) = setup("sealed");
        retire(&conn);
        cartridge_mark_erased(
            &conn,
            &crate::config::Config::default(),
            BARCODE,
            true,
            Globals::default(),
        )
        .unwrap();
        refused(&conn, "is erased");
    }

    /// Retired by another path: `cartridge retire`, `volume compact-finish`,
    /// `volume rewrite` (until 2.4.0), or with no record at all.
    #[test]
    fn a_volume_retired_by_another_path_is_refused_naming_it() {
        let (conn, _, _) = setup("sealed");
        cartridge_retire(
            &conn,
            &Config::default(),
            BARCODE,
            None,
            true,
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        refused(&conn, "`cartridge retire`");

        let (conn, _, _) = setup("sealed");
        crate::volume::recovery::compact_finish(&conn, &Config::default(), LABEL, true).unwrap();
        refused(&conn, "`volume compact-finish`");

        // `volume rewrite`'s own record of retiring its source.
        let (conn, v, _) = setup("sealed");
        conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1", [v])
            .unwrap();
        crate::db::events::log_event(
            &conn,
            "volume",
            v,
            Some(LABEL),
            "retired",
            Some("status"),
            Some("sealed"),
            Some("retired"),
            Some(
                &serde_json::json!({"by": "volume rewrite", "destination": "L6-NEW",
                                     "consent": "typed"})
                .to_string(),
            ),
            None,
        )
        .unwrap();
        refused(&conn, "`volume rewrite`");
        refused(
            &conn,
            &format!("`tapectl volume compact-read {LABEL}` stages them again"),
        );

        // No record: a catalog rebuilt from tape keeps no history.
        let (conn, v, _) = setup("sealed");
        conn.execute("UPDATE volumes SET status = 'retired' WHERE id = ?1", [v])
            .unwrap();
        refused(&conn, "no record");
    }

    /// A `volume retire`d volume whose cartridge was then retired
    /// permanently: `cartridge unretire` is the cartridge's way back.
    #[test]
    fn a_volume_on_a_retired_permanent_cartridge_is_refused() {
        let (conn, _, _) = setup("sealed");
        retire(&conn);
        cartridge_retire(
            &conn,
            &Config::default(),
            BARCODE,
            None,
            true,
            Globals {
                yes: true,
                ..Globals::default()
            },
        )
        .unwrap();
        refused(&conn, "cartridge unretire");
    }

    /// What the refusal of an erase tapectl began and did not record
    /// says (ADR-0012 item 339, RV-3).
    pub(crate) const ERASE_BEGAN: &str = "began after the retirement and was not recorded";

    /// A `cartridge erase` contact on cartridge `c`, as
    /// `volume::erase::erase_with_showing` leaves one: opened at
    /// `datetime('now', opened)`; closed with outcome `failed` when
    /// `closed` (a process that died leaves it open); and, when
    /// `reached_the_erase`, with the chip re-read journalled that the
    /// erase takes just before it writes (`cartridge_erase_recheck`).
    /// Returns the contact's id.
    pub(crate) fn erase_contact(
        conn: &Connection,
        c: i64,
        opened: &str,
        closed: bool,
        reached_the_erase: bool,
    ) -> i64 {
        conn.execute(
            "INSERT INTO cartridge_contacts
                 (cartridge_id, operation, device, opened_at, closed_at, outcome, detail)
             VALUES (?1, 'cartridge erase', '/dev/nst-test', datetime('now', ?2),
                     CASE WHEN ?3 THEN datetime('now', ?2) END,
                     CASE WHEN ?3 THEN 'failed' END,
                     CASE WHEN ?3 THEN 'the erase failed part-way' END)",
            params![c, opened, closed],
        )
        .unwrap();
        let contact = conn.last_insert_rowid();
        if reached_the_erase {
            conn.execute(
                "INSERT INTO mam_journal
                     (contact_id, device_sg, trigger, hook, ok, tool_argv, tapectl_version)
                 VALUES (?1, '/dev/sg-test', 'cartridge erase', 'cartridge_erase_recheck',
                         1, '[]', 'test')",
                [contact],
            )
            .unwrap();
        }
        contact
    }
}

/// Issue #540: an `aborted` write whose seal is recorded is one `volume
/// resume` re-confirms after a clean full verify, from these staged
/// slices (#280, #325), so the delete refuses it too, naming the verify,
/// the resume and the way to give that tape up; retired, the delete goes
/// through.
#[test]
fn delete_is_refused_while_an_aborted_write_can_be_reconfirmed() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (conn, snap_id, slices) = setup_deletable_snapshot(tmp.path());
    let volume_id = insert_volume(&conn, "VOL-SEALED");
    conn.execute(
        "UPDATE volumes SET status = 'initialized', sealed_at = datetime('now') WHERE id = ?1",
        params![volume_id],
    )
    .unwrap();
    insert_write(&conn, snap_id, volume_id, "aborted", None);
    crate::db::events::log_event(
        &conn,
        "volume",
        volume_id,
        Some("VOL-SEALED"),
        "write_aborted",
        None,
        None,
        Some("operator abandoned the unfinished write session (`volume abort`)"),
        None,
        None,
    )
    .unwrap();
    assert!(
        crate::volume::session::aborted_session_reconfirmable_after_verify(&conn, volume_id)
            .unwrap(),
        "the fixture is a re-confirmable aborted session"
    );

    let msg = snapshot_delete(&conn, "unit1", 1, true, true, false)
        .expect_err("a re-confirmable write's slices must not be deleted")
        .to_string();
    assert!(
        msg.contains("aborted write on volume \"VOL-SEALED\"") && msg.contains("cannot delete"),
        "{msg}"
    );
    crate::cli::remedy_commands::assert_names_parsing_commands(
        &msg,
        &[],
        &[
            "tapectl volume verify VOL-SEALED",
            "tapectl volume resume VOL-SEALED",
            "tapectl volume retire VOL-SEALED",
        ],
    );
    let dry = delete_dry_run(&conn, tmp.path()).unwrap_err().to_string();
    assert_eq!(dry, msg);
    assert!(slices.iter().all(|f| f.exists()));

    volume_retire(
        &conn,
        &Config::default(),
        "VOL-SEALED",
        Globals {
            yes: true,
            ..Globals::default()
        },
    )
    .unwrap();
    snapshot_delete(&conn, "unit1", 1, true, true, false)
        .expect("once that tape is given up, the delete goes through");
    assert_eq!(snapshot_rows(&conn, snap_id), 0);
}

/// #606 C-3: `cartridge retire` and `cartridge mark-erased` judge the
/// last-copy floor per mounted volume. Two open mounts on one cartridge,
/// whose volumes were each other's only other copy, would each pass. That
/// cannot arise: one cartridge never has two open mounts. These tests
/// are the proof, in two halves.
mod one_open_mount_per_cartridge {
    use super::*;

    /// Every production `.rs` file under `src/` (the files only
    /// `#[cfg(test)]` reaches skipped), every `#[cfg(test)]` module
    /// dropped wherever it stands (issue #654, the shared cut), and
    /// comment lines dropped: only statements count.
    fn production_sources() -> Vec<(String, String)> {
        crate::source_walk::production_sources()
            .into_iter()
            .map(|(path, text)| {
                let production = text
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                (path, production)
            })
            .collect()
    }

    /// Each statement that writes `cartridge_volumes` in production
    /// code, by file, with its text from the keyword on.
    fn writers(verb: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for (file, text) in production_sources() {
            let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            for (at, _) in flat.match_indices(verb) {
                let tail = &flat[at..(at + 160).min(flat.len())];
                if tail.contains("cartridge_volumes")
                    && tail.find("cartridge_volumes").unwrap() < 40
                {
                    found.push((file.clone(), tail.to_string()));
                }
            }
        }
        found
    }

    /// The only production INSERT is `mount_and_record`'s, which closes
    /// every other open mount on the cartridge first (the UPDATE just
    /// above it); every other production write to the table only closes
    /// a mount (sets `unmounted_at` to now); nothing replaces a row or
    /// reopens one.
    #[test]
    fn the_only_production_insert_is_mount_and_records() {
        let inserts = writers("INSERT INTO");
        assert_eq!(
            inserts.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(),
            vec!["volume/binding.rs"],
            "{inserts:#?}"
        );
        for verb in ["INSERT OR", "REPLACE INTO", "DELETE FROM"] {
            assert!(writers(verb).is_empty(), "{verb}: {:#?}", writers(verb));
        }
        let updates = writers("UPDATE");
        assert!(
            updates.len() >= 2,
            "positive control: the scan sees the closing UPDATEs: {updates:#?}"
        );
        for (file, text) in &updates {
            assert!(
                text.starts_with("UPDATE cartridge_volumes SET unmounted_at = datetime('now')"),
                "{file}: a production UPDATE that does more than close a mount: {text}"
            );
        }
        // And in binding.rs, the close of the cartridge's other mounts
        // comes before the insert.
        let binding = production_sources()
            .into_iter()
            .find(|(f, _)| f == "volume/binding.rs")
            .unwrap()
            .1;
        let close = binding
            .find("WHERE cartridge_id = ?1 AND unmounted_at IS NULL AND volume_id != ?2")
            .expect("mount_and_record closes the cartridge's other open mounts");
        let insert = binding.find("INSERT INTO cartridge_volumes").unwrap();
        assert!(close < insert);
    }

    /// The behaviour: three volumes bound in turn onto one cartridge
    /// through `mount_and_record` (what `volume init`, the late binding
    /// and `catalog rebuild` call) leave one open mount after each.
    #[test]
    fn binding_volumes_in_turn_leaves_one_open_mount() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO cartridges (barcode, media_type, nominal_capacity, status)
             VALUES ('BC-ONE', 'LTO-6', 2500000000000, 'available')",
            [],
        )
        .unwrap();
        let cart = conn.last_insert_rowid();
        let open = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM cartridge_volumes
                 WHERE cartridge_id = ?1 AND unmounted_at IS NULL",
                params![cart],
                |r| r.get(0),
            )
            .unwrap()
        };
        for label in ["L6-A", "L6-B", "L6-C"] {
            conn.execute(
                "INSERT INTO volumes (label, backend_type, backend_name, media_type,
                                      capacity_bytes, status)
                 VALUES (?1, 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed')",
                params![label],
            )
            .unwrap();
            let vol = conn.last_insert_rowid();
            let status: String = conn
                .query_row(
                    "SELECT status FROM cartridges WHERE id = ?1",
                    params![cart],
                    |r| r.get(0),
                )
                .unwrap();
            crate::volume::binding::mount_and_record(
                &conn,
                vol,
                cart,
                "BC-ONE",
                &status,
                None,
                &crate::tape::mam::MamInfo::default(),
                "volume init",
                true,
            )
            .unwrap();
            assert_eq!(open(&conn), 1, "after binding {label}");
        }
    }
}
