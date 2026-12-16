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
