//! What an older backup puts back beside volumes (review 18 C-2): a warehouse
//! deposit removed since, which would count as a copy and a place again, and a
//! volume's older place. The import says both, `audit` and the commands that
//! give a copy up go on saying the deposit until it is settled. The tape is
//! rows a write would have left; every command after them is the real binary's.

#[path = "common/cli.rs"]
mod cli;
use cli::{db, init_home, ok, run, shown, stderr, stdout};

use std::path::{Path, PathBuf};

/// A home with unit `solo` on volume `T1` at `home`, a deposit of it at `b2`,
/// and a backup of its catalog: that holds two copies in two places.
fn backed_up() -> (tempfile::TempDir, PathBuf) {
    let temp = init_home(&["--operator", "op"]);
    let home = temp.path();
    let dir = home.join("solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let dir = dir.to_str().unwrap();
    ok(
        home,
        &["unit", "init", dir, "--tenant", "op", "--name", "solo"],
    );
    ok(home, &["snapshot", "create", "solo"]);
    ok(home, &["stage", "create", "solo"]);
    for (key, value) in [
        ("defaults.min_copies", "2"),
        ("compaction.tape_only_safety_multiplier", "1"),
    ] {
        ok(home, &["config", "set", key, value]);
    }
    db(home)
        .execute_batch(
            "INSERT INTO volumes (label, uuid, backend_type, backend_name, media_type,
                                  capacity_bytes, status)
                  VALUES ('T1', 'uuid-1', 'lto', 'lto0', 'LTO-6', 2500000000000, 'sealed');
             INSERT INTO writes (stage_set_id, snapshot_id, volume_id, status)
                  SELECT ss.id, s.id, v.id, 'completed'
                    FROM stage_sets ss JOIN snapshots s ON s.id = ss.snapshot_id, volumes v;
             INSERT INTO write_positions (write_id, stage_slice_id, position, status)
                  SELECT w.id, sl.id, '5', 'written' FROM writes w, stage_slices sl;
             UPDATE snapshots SET status = 'current';",
        )
        .unwrap();
    ok(home, &["location", "add", "home"]);
    ok(home, &["location", "add", "away"]);
    ok(home, &["location", "add", "b2", "--kind", "warehouse"]);
    ok(home, &["volume", "move", "T1", "--to", "away"]);
    ok(home, &["volume", "deposit", "add", "T1", "--to", "b2"]);
    let backup = home.join("older.db");
    ok(home, &["db", "backup", backup.to_str().unwrap()]);
    // The replaced catalog is kept under a name of the second.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    (temp, backup)
}

fn audit(home: &Path) -> (Option<i32>, String) {
    // Whole: `--unit` leaves out what is said of the archive, the import too.
    let out = run(home, &["audit"]);
    (out.status.code(), stdout(&out))
}

/// The finding `catalog_imported`'s own line, or "".
fn imported(said: &str) -> String {
    said.lines()
        .find(|l| l.contains("[catalog_imported]"))
        .unwrap_or_default()
        .to_string()
}

const MARK: &[&str] = &["unit", "mark-tape-only", "solo"];
const DEPOSIT: &str = "had no deposit of \"T1\" at \"b2\", which counts as a copy here";

#[test]
fn a_removed_deposit_an_import_puts_back_is_said_until_it_is_settled() {
    let (temp, backup) = backed_up();
    let (home, backup) = (temp.path(), backup.to_str().unwrap());
    let (_, said) = audit(home);
    assert!(!said.contains("copy_count"), "two copies: {said}");
    ok(home, &["volume", "deposit", "remove", "T1", "--from", "b2"]);
    let (_, said) = audit(home);
    assert!(said.contains("has 1 copy, needs 2"), "{said}");

    // The dry run, the question, the closing lines.
    let named = "no deposit of volume \"T1\" at \"b2\"";
    let import = ["db", "import", backup];
    let dry = stdout(&ok(home, &[&["--dry-run"], &import[..]].concat()));
    assert!(
        dry.contains(named) && dry.contains("removed since"),
        "{dry}"
    );
    let out = run(home, &import);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(stderr(&out).contains(named), "{}", shown(&out));
    // Under `--json` it is on stderr, and every volume was judged.
    let out = ok(home, &[&["--json", "--dry-run"], &import[..]].concat());
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["returned_to_service"], serde_json::json!([]), "{doc}");
    assert!(stderr(&out).contains(named), "{}", shown(&out));
    let said = stdout(&ok(home, &[&["--yes"], &import[..]].concat()));
    assert!(
        said.contains(named) && said.contains("`tapectl volume deposit remove T1 --from b2`"),
        "{said}"
    );
    assert!(!said.contains("renamed"), "{said}");

    // It counts again, and whoever asks is told.
    let (_, said) = audit(home);
    assert!(!said.contains("copy_count"), "{said}");
    assert!(imported(&said).contains(DEPOSIT), "{said}");
    let out = run(home, MARK);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(stderr(&out).contains(DEPOSIT), "{}", shown(&out));
    let settle = stdout(&ok(home, &["--dry-run", "db", "settle-import"]));
    assert!(settle.contains(DEPOSIT), "{settle}");
    assert!(!settle.contains("no volume it brought back"), "{settle}");

    // The way it names, and then the settling.
    ok(home, &["volume", "deposit", "remove", "T1", "--from", "b2"]);
    ok(home, &["--yes", "db", "settle-import"]);
    let (_, said) = audit(home);
    assert_eq!(imported(&said), "", "{said}");
    assert!(said.contains("has 1 copy, needs 2"), "{said}");
}

/// A warehouse renamed since is the same warehouse, and an older place is said
/// and leaves nothing in doubt: `mark-tape-only` asks nothing.
#[test]
fn a_renamed_warehouse_is_no_removed_deposit_and_an_older_place_is_said() {
    let (temp, backup) = backed_up();
    let (home, backup) = (temp.path(), backup.to_str().unwrap());
    ok(home, &["location", "rename", "b2", "glacier"]);
    ok(home, &["volume", "move", "T1", "--to", "home"]);
    let import = ["db", "import", backup];
    let moved = "volume \"T1\" is at \"home\" in the catalog it replaces and at \"away\" in";
    let out = run(home, &import);
    assert!(stderr(&out).contains(moved), "{}", shown(&out));
    let said = stdout(&ok(home, &[&["--yes"], &import[..]].concat()));
    assert!(!said.contains("deposit"), "{said}");
    assert!(
        said.contains(
            "volume \"T1\" was at \"home\" in the catalog it replaced, and is at \"away\""
        ) && said.contains("`tapectl volume move T1 --to home`"),
        "{said}"
    );
    let settle = stdout(&ok(home, &["--dry-run", "db", "settle-import"]));
    assert!(
        settle.contains("and had volume \"T1\" at \"home\""),
        "{settle}"
    );
    assert!(settle.contains("no volume it brought back"), "{settle}");
    ok(home, MARK);
}

/// Into a catalog of another history the name is what says a place is the
/// same; where there is no such name, the deposit may be there under another.
#[test]
fn into_another_history_a_place_is_known_by_its_name() {
    let (temp, backup) = backed_up();
    let backup = backup.to_str().unwrap();
    for (place, said_as) in [("b2", None), ("other", Some("or its place renamed"))] {
        let anew = init_home(&[]);
        let home = anew.path();
        ok(home, &["location", "add", "away"]);
        ok(home, &["location", "add", place, "--kind", "warehouse"]);
        db(home)
            .execute_batch(
                "INSERT INTO volumes (label, uuid, backend_type, backend_name, capacity_bytes,
                                      status, location_id)
                      SELECT 'T1', 'uuid-1', 'lto', 'lto0', 1, 'sealed', id
                        FROM locations WHERE name = 'away';",
            )
            .unwrap();
        ok(home, &["volume", "deposit", "add", "T1", "--to", place]);
        let dry = stdout(&ok(home, &["--dry-run", "db", "import", backup]));
        match said_as {
            None => assert!(!dry.contains("deposit"), "{dry}"),
            Some(renamed) => assert!(
                dry.contains("no deposit of volume \"T1\" at \"b2\"") && dry.contains(renamed),
                "{dry}"
            ),
        }
        assert!(!dry.contains("puts the older place back"), "{dry}");
    }
    drop(temp);
}
