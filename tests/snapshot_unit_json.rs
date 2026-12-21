//! `snapshot diff` refuses a purged version, and `--json` carries what the
//! text shows (ADR-0012 item 355, Q71), through the real binary.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{db, ok, run, shown, stderr, stdout};

fn json(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_str(&stdout(out)).unwrap_or_else(|e| panic!("{e}: {}", shown(out)))
}

fn unit_with_two_versions() -> (TempDir, TempDir) {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(home.path(), &["tenant", "add", "acme"]);
    let root = TempDir::new().unwrap();
    let d = root.path().join("u1");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("a.txt"), "one").unwrap();
    std::fs::write(d.join("b.txt"), "bee").unwrap();
    ok(
        home.path(),
        &[
            "unit",
            "init",
            d.to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            "u1",
        ],
    );
    ok(home.path(), &["snapshot", "create", "u1"]);
    std::fs::write(d.join("a.txt"), "changed!").unwrap();
    std::fs::remove_file(d.join("b.txt")).unwrap();
    std::fs::write(d.join("c.txt"), "new").unwrap();
    ok(home.path(), &["snapshot", "create", "u1"]);
    (home, root)
}

/// U4: a purged side is refused by name, in text and in --json.
#[test]
fn snapshot_diff_refuses_a_purged_version() {
    let (home, _root) = unit_with_two_versions();
    // positive control first: a real diff works.
    ok(
        home.path(),
        &["snapshot", "diff", "u1", "--v1", "1", "--v2", "2"],
    );
    db(home.path())
        .execute(
            "UPDATE snapshots SET status = 'purged' WHERE version = 1",
            [],
        )
        .unwrap();
    for extra in [vec![], vec!["--json"]] {
        let mut args = vec!["snapshot", "diff", "u1", "--v1", "1", "--v2", "2"];
        args.extend(extra);
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{}", shown(&out));
        let e = stderr(&out);
        assert!(e.contains("v1") && e.contains("purged"), "{}", shown(&out));
    }
}

/// U5: `snapshot diff --json` carries the files, as new keys only.
#[test]
fn snapshot_diff_json_lists_the_files() {
    let (home, _root) = unit_with_two_versions();
    let out = ok(
        home.path(),
        &["snapshot", "diff", "u1", "--v1", "1", "--v2", "2", "--json"],
    );
    let v = json(&out);
    assert_eq!(v["added"], 1, "the counts stay: {v}");
    assert_eq!(v["removed"], 1);
    assert_eq!(v["modified"], 1);
    let files = &v["files"];
    assert_eq!(files["added"][0]["path"], "c.txt", "{v}");
    assert_eq!(files["removed"][0]["path"], "b.txt", "{v}");
    assert_eq!(files["modified"][0]["path"], "a.txt", "{v}");
    assert_eq!(files["modified"][0]["old_size"], 3);
    assert_eq!(files["modified"][0]["new_size"], 8);
}

/// U5: `unit init-bulk --json` names each folder and why it was skipped.
#[test]
fn init_bulk_json_names_each_folder() {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(home.path(), &["tenant", "add", "acme"]);
    let root = tempfile::Builder::new().prefix("bulk").tempdir().unwrap();
    for n in ["one", "two"] {
        std::fs::create_dir_all(root.path().join(n)).unwrap();
    }
    let first = ok(
        home.path(),
        &[
            "unit",
            "init-bulk",
            root.path().to_str().unwrap(),
            "--tenant",
            "acme",
            "--json",
        ],
    );
    let v = json(&first);
    assert_eq!(v["success"], 2, "{v}");
    assert_eq!(v["failed"], 0);
    let units = v["units"].as_array().unwrap();
    assert_eq!(units.len(), 2, "{v}");
    assert!(
        units
            .iter()
            .all(|u| u["id"].is_i64() && u["error"].is_null()),
        "{v}"
    );
    // rerun: both are already units, so each is a named skip.
    let again = ok(
        home.path(),
        &[
            "unit",
            "init-bulk",
            root.path().to_str().unwrap(),
            "--tenant",
            "acme",
            "--json",
        ],
    );
    let v = json(&again);
    assert_eq!(v["failed"], 2, "{v}");
    let units = v["units"].as_array().unwrap();
    assert!(
        units
            .iter()
            .all(|u| u["id"].is_null() && u["error"].is_string()),
        "{v}"
    );
    assert!(
        units
            .iter()
            .any(|u| u["path"].as_str().unwrap().ends_with("/one")),
        "{v}"
    );
}

/// Review 15 #23 (UX2-1, ADR-0012 item 212): a mistyped `--tenant` is an
/// error (exit 2) before the walk, not one skip per folder and exit 0.
#[test]
fn init_bulk_refuses_an_unknown_tenant_before_the_walk() {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(home.path(), &["tenant", "add", "acme"]);
    let root = tempfile::Builder::new().prefix("bulk").tempdir().unwrap();
    for n in ["one", "two"] {
        std::fs::create_dir_all(root.path().join(n)).unwrap();
    }
    let out = run(
        home.path(),
        &[
            "unit",
            "init-bulk",
            root.path().to_str().unwrap(),
            "--tenant",
            "acmee",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(stderr(&out).contains("acmee"), "{}", shown(&out));
    assert!(!stdout(&out).contains("skip:"), "{}", shown(&out));
    // Positive control: the right tenant registers both.
    let good = ok(
        home.path(),
        &[
            "unit",
            "init-bulk",
            root.path().to_str().unwrap(),
            "--tenant",
            "acme",
            "--json",
        ],
    );
    assert_eq!(json(&good)["success"], 2, "{}", shown(&good));
}

/// U5: `unit discover --json` says a watch root was skipped.
#[test]
fn discover_json_names_a_skipped_root() {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    let cfg = home.path().join(".tapectl/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        text.contains("watch_roots = []"),
        "the fixture's default config"
    );
    let text = text.replace(
        "watch_roots = []",
        "watch_roots = [\"/nonexistent-watch-root\"]",
    );
    std::fs::write(&cfg, text).unwrap();
    let out = ok(home.path(), &["unit", "discover", "--json"]);
    let v = json(&out);
    assert_eq!(v["created"], 0, "{v}");
    assert_eq!(v["skipped_roots"][0], "/nonexistent-watch-root", "{v}");
}

/// Q72 (U10): a lookup that fails for any reason but "no such row" is that
/// error, not "not found" (a busy catalog must exit 75, not 2). A catalog
/// whose `snapshots` table cannot be read stands in for it.
#[test]
fn snapshot_diff_does_not_call_a_catalog_error_not_found() {
    let (home, _root) = unit_with_two_versions();
    db(home.path())
        .execute_batch("ALTER TABLE snapshots RENAME TO snapshots_hidden")
        .unwrap();
    let out = run(
        home.path(),
        &["snapshot", "diff", "u1", "--v1", "1", "--v2", "2"],
    );
    assert!(!out.status.success());
    assert!(!stderr(&out).contains("not found"), "{}", shown(&out));
}

/// A unit `u1` of the files `names` (content "one"), snapshotted as v1.
fn unit_v1(names: &[&str]) -> (TempDir, TempDir, std::path::PathBuf) {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(home.path(), &["tenant", "add", "acme"]);
    let root = TempDir::new().unwrap();
    let d = root.path().join("u1");
    std::fs::create_dir_all(&d).unwrap();
    for n in names {
        std::fs::write(d.join(n), "one").unwrap();
    }
    ok(
        home.path(),
        &[
            "unit",
            "init",
            d.to_str().unwrap(),
            "--tenant",
            "acme",
            "--name",
            "u1",
        ],
    );
    ok(home.path(), &["snapshot", "create", "u1"]);
    (home, root, d)
}

fn diff_json(home: &std::path::Path) -> serde_json::Value {
    json(&ok(
        home,
        &["snapshot", "diff", "u1", "--v1", "1", "--v2", "2", "--json"],
    ))
}

/// ADR-0012 item 356 (Q75), U1: a staged version holds hashes and a newer
/// snapshot does not; the diff compares hashes only when both sides have
/// one, so an untouched file is not "modified" and the changed one is.
#[test]
fn snapshot_diff_of_a_staged_and_an_unstaged_version_is_not_all_modified() {
    let (home, _root, d) = unit_v1(&["a.txt", "b.txt"]);
    std::fs::write(d.join("b.txt"), "changed!").unwrap();
    ok(home.path(), &["snapshot", "create", "u1"]);
    // v1 as `stage create` leaves it: hashed. v2 is not.
    db(home.path())
        .execute(
            "UPDATE file_versions SET sha256 = zeroblob(32)
              WHERE snapshot_id = (SELECT id FROM snapshots WHERE version = 1)",
            [],
        )
        .unwrap();
    let v = diff_json(home.path());
    assert_eq!(v["modified"], 1, "{v}");
    assert!(v["unchanged"].as_i64().unwrap() >= 1, "{v}");
    assert_eq!(v["files"]["modified"][0]["path"], "b.txt", "{v}");
}

/// Q75, U1: two unstaged versions; a same-size edit with a new mtime is
/// modified (size alone, with both hashes NULL, read it as unchanged).
#[test]
fn snapshot_diff_sees_an_unstaged_same_size_edit_by_its_mtime() {
    let (home, _root, d) = unit_v1(&["a.txt", "b.txt"]);
    std::fs::write(d.join("a.txt"), "two").unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(d.join("a.txt"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    ok(home.path(), &["snapshot", "create", "u1"]);
    let v = diff_json(home.path());
    assert_eq!(v["modified"], 1, "{v}");
    assert!(v["unchanged"].as_i64().unwrap() >= 1, "{v}");
    assert_eq!(v["files"]["modified"][0]["path"], "a.txt", "{v}");
    assert_eq!(
        v["files"]["modified"][0]["old_size"], v["files"]["modified"][0]["new_size"],
        "{v}"
    );
}

/// Q75, U2: the lists, in text and in --json, are sorted by path.
#[test]
fn snapshot_diff_lists_are_sorted_by_path() {
    let names: Vec<String> = (0..24)
        .map(|i| format!("f{:02}.txt", (i * 7) % 24))
        .collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let (home, _root, d) = unit_v1(&["keep.txt"]);
    for n in &refs {
        std::fs::write(d.join(n), "new").unwrap();
    }
    ok(home.path(), &["snapshot", "create", "u1"]);
    let mut want: Vec<String> = names.clone();
    want.sort();
    for _ in 0..3 {
        let v = diff_json(home.path());
        let got: Vec<String> = v["files"]["added"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, want, "{v}");
        let text = stdout(&ok(
            home.path(),
            &["snapshot", "diff", "u1", "--v1", "1", "--v2", "2"],
        ));
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("+ "))
            .collect();
        let mut sorted = lines.clone();
        sorted.sort();
        assert_eq!(lines, sorted, "{text}");
    }
}

/// ADR-0012 item 356 (Q77), U5: `catalog list --version` of a purged
/// version is refused by name, not read as an empty version.
#[test]
fn catalog_list_refuses_a_purged_version() {
    let (home, _root) = unit_with_two_versions();
    // positive control: the live version lists its files.
    let live = ok(home.path(), &["catalog", "list", "u1", "--version", "1"]);
    assert!(stdout(&live).contains("a.txt"), "{}", shown(&live));
    db(home.path())
        .execute(
            "UPDATE snapshots SET status = 'purged' WHERE version = 1",
            [],
        )
        .unwrap();
    for extra in [vec![], vec!["--json"]] {
        let mut args = vec!["catalog", "list", "u1", "--version", "1"];
        args.extend(extra);
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{}", shown(&out));
        let e = stderr(&out);
        assert!(e.contains("v1") && e.contains("purged"), "{}", shown(&out));
    }
}

/// Review 15 #40 (X4-4): `catalog list` with no `--version` picks the newest
/// version, and refuses it by name when it is purged, as Q77 refuses it by
/// `--version`; it never lists it as an empty version.
#[test]
fn catalog_list_refuses_a_purged_newest_version_by_default() {
    let (home, _root) = unit_with_two_versions();
    // positive control: the newest version lists by default.
    let live = ok(home.path(), &["catalog", "list", "u1"]);
    assert!(stdout(&live).contains("c.txt"), "{}", shown(&live));
    db(home.path())
        .execute(
            "UPDATE snapshots SET status = 'purged' WHERE version = 2",
            [],
        )
        .unwrap();
    for extra in [vec![], vec!["--json"]] {
        let mut args = vec!["catalog", "list", "u1"];
        args.extend(extra);
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{}", shown(&out));
        let e = stderr(&out);
        assert!(e.contains("v2") && e.contains("purged"), "{}", shown(&out));
    }
}
