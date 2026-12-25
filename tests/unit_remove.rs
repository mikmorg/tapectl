//! `unit remove` through the real binary: what it says before it asks, what
//! it drops, what it leaves, and that the command `audit` names for a unit no
//! tape holds whose folder is gone ends that state.

#[path = "common/cli.rs"]
mod cli;
use cli::{count, db, init_home, ok, run, shown, stderr, stdout};

const COUNTS: [&str; 6] = [
    "SELECT COUNT(*) FROM units",
    "SELECT COUNT(*) FROM snapshots",
    "SELECT COUNT(*) FROM stage_sets",
    "SELECT COUNT(*) FROM stage_slices",
    "SELECT COUNT(*) FROM paths",
    "SELECT COUNT(*) FROM unit_tags",
];

/// `(rows of each table, staged files)`.
fn held(home: &std::path::Path) -> (Vec<i64>, usize) {
    let files = std::fs::read_dir(home.join(".tapectl/staging"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".age")
        })
        .count();
    (held_rows(home), files)
}

#[test]
fn a_staged_never_written_unit_leaves_the_catalog_and_its_folder_stays() {
    let home = init_home(&["--operator", "op"]);
    let home = home.path();
    let photos = home.join("photos");
    for unit in ["a", "b"] {
        std::fs::create_dir_all(photos.join(unit)).unwrap();
        std::fs::write(photos.join(unit).join("f.txt"), "x").unwrap();
    }
    let root = photos.to_str().unwrap();
    ok(
        home,
        &["collection", "add", "photos", root, "--tenant", "op"],
    );
    ok(home, &["collection", "sync"]);
    ok(home, &["unit", "tag", "photos/a", "--add", "old"]);
    ok(home, &["snapshot", "create", "photos/a"]);
    ok(home, &["stage", "create", "photos/a"]);
    let before = held(home);
    // Its paths: the folder itself, the dotfile and f.txt.
    assert_eq!(before.0, [2, 1, 1, 1, 3, 1], "{before:?}");
    assert_eq!(before.1, 1);
    let dotfile = photos.join("a/.tapectl-unit.toml");
    let dotfile_was = std::fs::read(&dotfile).unwrap();

    // No terminal and no --yes: refused, with what it would drop.
    let out = run(home, &["unit", "remove", "photos/a"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    let said = stderr(&out);
    for fact in [
        "re-run with --yes",
        "unit \"photos/a\" (active), 1 snapshot (v1 staged)",
        "1 staged file (",
        "this catalog has no record of a tape that holds or held this unit; if the catalog came \
         from a backup or a Heir Kit, rebuild it first from each tape written since",
        ".tapectl-unit.toml in it are not touched",
        "`tapectl collection sync` registers it again",
    ] {
        assert!(said.contains(fact), "{fact:?} in: {said}");
    }
    assert!(!said.contains("ONLY COPY"), "the folder is there: {said}");
    // The dry run: the same words, and nothing changed.
    let out = ok(home, &["--dry-run", "unit", "remove", "photos/a"]);
    assert!(
        stdout(&out).contains("1 snapshot (v1 staged)"),
        "{}",
        shown(&out)
    );
    let out = ok(home, &["--dry-run", "--json", "unit", "remove", "photos/a"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["dry_run"], true, "{v}");
    assert_eq!(held(home), before);

    let out = ok(home, &["--yes", "unit", "remove", "photos/a"]);
    let said = stdout(&out);
    assert!(
        said.contains("removed from the catalog, with 1 snapshot and 1 staged file"),
        "{said}"
    );
    assert!(
        said.contains("this catalog had no record of a tape that holds or held it"),
        "{said}"
    );
    assert_eq!(held(home), (vec![1, 0, 0, 0, 0, 0], 0));
    ok(home, &["db", "fsck"]);
    assert_eq!(std::fs::read(&dotfile).unwrap(), dotfile_was);
    assert!(photos.join("a/f.txt").exists());
    let out = run(home, &["unit", "remove", "photos/a"]);
    assert_eq!(out.status.code(), Some(2));

    // As it said: the folder is registered again, and goes through again.
    ok(home, &["collection", "sync"]);
    assert_eq!(held(home).0[0], 2);
    ok(home, &["snapshot", "create", "photos/a"]);
    ok(home, &["stage", "create", "photos/a"]);
}

/// A unit never archived whose folder is gone had no way out: `unit
/// mark-tape-only` refuses it, and there is nothing to snapshot. The command
/// `audit` names now ends it.
#[test]
fn the_command_audit_names_ends_a_never_archived_unit_whose_folder_is_gone() {
    let home = init_home(&["--operator", "op"]);
    let home = home.path();
    let dir = home.join("solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let path = dir.to_str().unwrap();
    ok(
        home,
        &["unit", "init", path, "--tenant", "op", "--name", "solo"],
    );
    std::fs::remove_dir_all(&dir).unwrap();

    let out = run(home, &["audit", "--action-plan", "--unit", "solo"]);
    let plan = stdout(&out);
    let named = "if it is gone for good, tapectl unit remove solo ";
    assert!(plan.contains(named), "{plan}");
    assert!(plan.contains("put the folder "), "{plan}");
    assert!(
        plan.contains("if this catalog came from a backup or a Heir Kit, rebuild it"),
        "{plan}"
    );

    let out = ok(home, &["--yes", "--json", "unit", "remove", "solo"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(
        (v["unit"].as_str(), v["removed"].as_bool()),
        (Some("solo"), Some(true)),
        "{v}"
    );
    let plan = stdout(&run(home, &["audit", "--action-plan"]));
    assert!(!plan.contains("solo"), "{plan}");
}

/// The staging disk is not there: the unit's staged slices are not "no staged
/// files". Refused, and both ways on it names are followed: the disk back, and
/// the slices given up.
#[test]
fn a_unit_whose_staging_disk_is_away_is_not_removed() {
    let home = init_home(&["--operator", "op"]);
    let home = home.path();
    let dir = home.join("solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let path = dir.to_str().unwrap();
    ok(
        home,
        &["unit", "init", path, "--tenant", "op", "--name", "solo"],
    );
    ok(home, &["snapshot", "create", "solo"]);
    ok(home, &["stage", "create", "solo"]);
    let staging = home.join(".tapectl/staging");
    let away = home.join("away");
    std::fs::rename(&staging, &away).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    for args in [
        &["unit", "remove", "solo"][..],
        &["--dry-run", "unit", "remove", "solo"],
        &["--yes", "unit", "remove", "solo"],
    ] {
        let out = run(home, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", shown(&out));
        assert!(
            stderr(&out).contains("1 staged file the catalog holds for it is not there: "),
            "{args:?}: {}",
            shown(&out)
        );
    }
    assert_eq!(count(&db(home), "SELECT COUNT(*) FROM stage_slices"), 1);

    // The disk is back: it is asked again, with the file named.
    std::fs::rename(&away, &staging).unwrap();
    let out = ok(home, &["--dry-run", "unit", "remove", "solo"]);
    assert!(stdout(&out).contains("1 staged file ("), "{}", shown(&out));

    // Gone for good: the command the refusal names, answered with --yes, then
    // the removal.
    std::fs::remove_dir_all(&staging).unwrap();
    let said = stderr(&run(home, &["unit", "remove", "solo"]));
    let named = "tapectl stage clean --unit solo --version 1 --force";
    assert!(said.contains(named), "{said}");
    let args: Vec<&str> = named.split(' ').skip(1).chain(["--yes"]).collect();
    ok(home, &args);
    ok(home, &["--yes", "unit", "remove", "solo"]);
    assert_eq!(held_rows(home), [0, 0, 0, 0, 0, 0]);
}

fn held_rows(home: &std::path::Path) -> Vec<i64> {
    let conn = db(home);
    COUNTS.iter().map(|sql| count(&conn, sql)).collect()
}

/// v1 staged and unwritten, v2 snapshotted, the folder gone: v1's slices are
/// all there is of its data. `audit` names their write and not the removal, as
/// `status` does, and the removal says so under `--yes` too, and does it.
#[test]
fn an_older_versions_staged_slices_are_the_only_copy() {
    let home = init_home(&["--operator", "op"]);
    let home = home.path();
    let dir = home.join("solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let path = dir.to_str().unwrap();
    ok(
        home,
        &["unit", "init", path, "--tenant", "op", "--name", "solo"],
    );
    ok(home, &["snapshot", "create", "solo"]);
    ok(home, &["stage", "create", "solo"]);
    std::fs::write(dir.join("g.txt"), "y").unwrap();
    ok(home, &["snapshot", "create", "solo"]);
    const ONLY: &str = "THE STAGED FILES MAY BE THE ONLY COPY of solo v1: ";
    let out = ok(home, &["--dry-run", "unit", "remove", "solo"]);
    assert!(!stdout(&out).contains(ONLY), "control: {}", shown(&out));
    std::fs::remove_dir_all(&dir).unwrap();

    let write = "tapectl volume write <NEW-LABEL> --init --full-confirm --move-to <";
    let plan = stdout(&run(home, &["audit", "--action-plan", "--unit", "solo"]));
    assert!(
        plan.contains(write) && !plan.contains("unit remove"),
        "{plan}"
    );
    let status = stdout(&run(home, &["status"]));
    assert!(status.contains(write), "{status}");

    let out = run(home, &["unit", "remove", "solo"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains(ONLY), "{}", shown(&out));
    let out = ok(home, &["--yes", "unit", "remove", "solo"]);
    assert!(stderr(&out).contains(ONLY), "{}", shown(&out));
    assert_eq!(held(home), (vec![0; 6], 0));
}

/// What the removal says registers a folder again does: outside a collection
/// and a watch root the dotfile goes first, for `unit init` refuses a folder
/// that has one; under a watch root, `unit discover`; with no dotfile,
/// `unit init` alone.
#[test]
fn what_is_said_to_register_the_folder_again_does() {
    let home = init_home(&["--operator", "op"]);
    let home = home.path();
    let dir = home.join("roots/solo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    let path = dir.to_str().unwrap();
    let init = ["unit", "init", path, "--tenant", "op", "--name", "solo"];
    let units = || count(&db(home), "SELECT COUNT(*) FROM units");
    let remove = || stdout(&ok(home, &["--yes", "unit", "remove", "solo"]));
    ok(home, &init);

    let said = remove();
    assert!(
        said.contains("remove that .tapectl-unit.toml first, then run `tapectl unit init`"),
        "{said}"
    );
    assert_eq!(run(home, &init).status.code(), Some(2), "it is refused");
    std::fs::remove_file(dir.join(".tapectl-unit.toml")).unwrap();
    ok(home, &init);
    assert_eq!(units(), 1);

    let roots = home.join("roots");
    let set = format!("[\"{}\"]", roots.display());
    ok(home, &["config", "set", "discovery.watch_roots", &set]);
    let said = remove();
    assert!(
        said.contains("`tapectl unit discover` registers it"),
        "{said}"
    );
    ok(home, &["unit", "discover"]);
    assert_eq!(units(), 1);

    std::fs::remove_file(dir.join(".tapectl-unit.toml")).unwrap();
    let said = remove();
    assert!(
        said.contains("is not touched: `tapectl unit init` registers it again"),
        "{said}"
    );
    ok(home, &init);
    assert_eq!(units(), 1);
}
