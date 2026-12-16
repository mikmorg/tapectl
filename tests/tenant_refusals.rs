//! Review round 5's tenant and key refusals (ADR-0012 item 355, Q67-Q69),
//! through the real binary against a throwaway home. Each test asserts on
//! the catalog, not only on what was printed.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{count, db, ok, run, shown, stderr};

fn home_with(tenants: &[&str]) -> TempDir {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    for t in tenants {
        ok(home.path(), &["tenant", "add", t]);
    }
    home
}

fn events(home: &TempDir) -> i64 {
    count(&db(home.path()), "SELECT COUNT(*) FROM events")
}

/// Q67: a deleted tenant is not a target of reassign, unit init, key
/// generate / import / rotate, in a real run or a dry run, and none logs.
#[test]
fn a_deleted_tenant_is_refused_as_a_target_by_name() {
    let home = home_with(&["old", "family", "other"]);
    ok(home.path(), &["tenant", "delete", "old"]);
    let before = events(&home);
    let dir = TempDir::new().unwrap();
    let d = dir.path().join("u1");
    std::fs::create_dir_all(&d).unwrap();
    let d = d.to_str().unwrap().to_string();

    let cases: Vec<Vec<&str>> = vec![
        vec!["tenant", "reassign", "family", "--to", "old"],
        vec!["tenant", "reassign", "family", "--to", "old", "--dry-run"],
        vec!["unit", "init", &d, "--tenant", "old"],
        vec!["key", "generate", "--tenant", "old", "--alias", "x"],
        vec!["key", "rotate", "--tenant", "old"],
        vec![
            "key",
            "import",
            "--tenant",
            "old",
            "--alias",
            "x",
            "/nonexistent.pub",
        ],
    ];
    for args in cases {
        let out = run(home.path(), &args);
        assert!(
            !out.status.success(),
            "{args:?} must be refused\n{}",
            shown(&out)
        );
        let e = stderr(&out);
        assert!(
            e.contains("\"old\"") && e.contains("deleted"),
            "{args:?} must name the deleted tenant\n{}",
            shown(&out)
        );
    }
    assert_eq!(events(&home), before, "a refusal logs no event");
    // positive control: the live tenant is still a target.
    ok(
        home.path(),
        &["tenant", "reassign", "family", "--to", "other", "--dry-run"],
    );
}

/// Q67: deleting an already-deleted tenant is refused and logs nothing.
#[test]
fn a_second_tenant_delete_is_refused_and_logs_nothing() {
    let home = home_with(&["old"]);
    ok(home.path(), &["tenant", "delete", "old"]);
    let before = events(&home);
    for args in [
        vec!["tenant", "delete", "old"],
        vec!["tenant", "delete", "old", "--dry-run"],
    ] {
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{args:?}\n{}", shown(&out));
        assert!(stderr(&out).contains("deleted"), "{}", shown(&out));
    }
    assert_eq!(events(&home), before);
}

/// Q67: `tenant reassign A --to A` is refused and logs nothing.
#[test]
fn reassigning_a_tenant_to_itself_is_refused() {
    let home = home_with(&["a"]);
    let before = events(&home);
    for args in [
        vec!["tenant", "reassign", "a", "--to", "a"],
        vec!["tenant", "reassign", "a", "--to", "a", "--dry-run"],
    ] {
        let out = run(home.path(), &args);
        assert!(!out.status.success(), "{args:?}\n{}", shown(&out));
        assert!(stderr(&out).contains("itself"), "{}", shown(&out));
    }
    assert_eq!(events(&home), before);
}

