//! `key generate` refuses bad input before it writes (ADR-0012 item 355,
//! Q69), through the real binary.

use tempfile::TempDir;

#[path = "common/cli.rs"]
mod cli;
use cli::{count, db, ok, run, shown, stderr};

fn home_with_alice() -> TempDir {
    let home = TempDir::new().unwrap();
    ok(home.path(), &["init"]);
    ok(home.path(), &["tenant", "add", "alice"]);
    home
}

fn key_files(home: &TempDir) -> Vec<String> {
    let mut v: Vec<String> = walkdir::WalkDir::new(home.path().join(".tapectl").join("keys"))
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().display().to_string())
        .filter(|p| p.contains("alice-"))
        .collect();
    v.sort();
    v
}

/// U2: `--key-type escrow` is refused by name, writes no file, and the retry
/// with a valid type is not blocked by an orphan.
#[test]
fn a_bad_key_type_is_refused_before_any_file_is_written() {
    let home = home_with_alice();
    let base = key_files(&home);
    let out = run(
        home.path(),
        &[
            "key",
            "generate",
            "--tenant",
            "alice",
            "--alias",
            "2027",
            "--key-type",
            "escrow",
        ],
    );
    assert!(!out.status.success(), "{}", shown(&out));
    let e = stderr(&out);
    assert!(
        e.contains("primary") && e.contains("backup"),
        "names the values: {e}"
    );
    assert!(
        !e.contains("CHECK constraint"),
        "no raw constraint error: {e}"
    );
    assert_eq!(key_files(&home), base, "a refusal leaves no key file");
    // positive control: the retry works.
    ok(
        home.path(),
        &[
            "key",
            "generate",
            "--tenant",
            "alice",
            "--alias",
            "2027",
            "--key-type",
            "backup",
        ],
    );
    assert_eq!(key_files(&home).len(), base.len() + 2);
}

/// U3: an alias that is not a path segment is refused and nothing is written.
#[test]
fn an_alias_with_a_separator_or_dotdot_is_refused() {
    let home = home_with_alice();
    let base = key_files(&home);
    for alias in ["a/b", "../z", ".."] {
        let out = run(
            home.path(),
            &["key", "generate", "--tenant", "alice", "--alias", alias],
        );
        assert!(!out.status.success(), "{alias}\n{}", shown(&out));
        assert!(
            stderr(&out).contains("invalid key alias"),
            "{alias}\n{}",
            shown(&out)
        );
        let out = run(
            home.path(),
            &[
                "key",
                "import",
                "--tenant",
                "alice",
                "--alias",
                alias,
                "/nonexistent.pub",
            ],
        );
        assert!(!out.status.success(), "{alias}\n{}", shown(&out));
        assert!(
            stderr(&out).contains("invalid key alias"),
            "{alias}\n{}",
            shown(&out)
        );
    }
    assert_eq!(key_files(&home), base);
    assert!(!home.path().join(".tapectl/keys/alice-a").exists());
}

/// U2: a catalog alias already taken (its file is absent) is refused by the
/// insert, and leaves no orphan key file.
#[test]
fn a_catalog_alias_collision_leaves_no_orphan_file() {
    let home = home_with_alice();
    let conn = db(home.path());
    let id: i64 = conn
        .query_row("SELECT id FROM tenants WHERE name = 'alice'", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "INSERT INTO encryption_keys (tenant_id, alias, fingerprint, public_key, key_type)
         VALUES (?1, 'alice-mine', 'fp-x', 'pk-x', 'primary')",
        rusqlite::params![id],
    )
    .unwrap();
    drop(conn);
    let base = key_files(&home);
    let out = run(
        home.path(),
        &["key", "generate", "--tenant", "alice", "--alias", "mine"],
    );
    assert!(!out.status.success(), "{}", shown(&out));
    assert_eq!(
        key_files(&home),
        base,
        "a refused generate leaves no orphan key file"
    );
    let conn = db(home.path());
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM encryption_keys WHERE alias = 'alice-mine'"
        ),
        1
    );
}
